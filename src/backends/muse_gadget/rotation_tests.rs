use super::*;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink};
use std::sync::atomic::AtomicUsize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;

fn fixture_store() -> tempfile::TempDir {
    let directory = tempfile::tempdir().unwrap();
    std::fs::set_permissions(directory.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    for (name, value) in [
        ("identity.json", json!({"mac": "02:00:00:00:00:01"})),
        (
            "pairing.json",
            json!({
                "access_token": "fixture-old",
                "refresh_token": "hatch_refresh:fixture-rotate",
                "node_id": "homelink-abcdef",
                "keep": "fixture metadata"
            }),
        ),
    ] {
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(directory.path().join(name))
            .unwrap();
        serde_json::to_writer(file, &value).unwrap();
    }
    directory
}

struct FixtureProvider {
    origin: String,
    gets: Arc<AtomicUsize>,
    stale_gets: Arc<AtomicUsize>,
    refreshes: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for FixtureProvider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone, Copy)]
enum RefreshReply {
    Rotated,
    Unauthorized,
    Disconnect,
    FailLocalRename,
}

impl FixtureProvider {
    async fn start(store: PathBuf, outcome: RefreshReply) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let gets = Arc::new(AtomicUsize::new(0));
        let all_gets = gets.clone();
        let stale_gets = Arc::new(AtomicUsize::default());
        let refreshes = Arc::new(AtomicUsize::default());
        let network_stale = stale_gets.clone();
        let network_refreshes = refreshes.clone();
        let task = tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                socket.read_line(&mut line).await.unwrap();
                let path = line.trim_end().to_string();
                let mut headers = HashMap::new();
                loop {
                    line.clear();
                    socket.read_line(&mut line).await.unwrap();
                    if line == "\r\n" || line.is_empty() {
                        break;
                    }
                    let (name, value) = line.split_once(':').unwrap();
                    headers.insert(name.to_ascii_lowercase(), value.trim().to_string());
                }
                let mut input = vec![
                    0;
                    headers
                        .get("content-length")
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(0)
                ];
                socket.read_exact(&mut input).await.unwrap();
                let (status, output) = match path.as_str() {
                    "GET /fetch_vms HTTP/1.1" => {
                        all_gets.fetch_add(1, Ordering::Relaxed);
                        assert_eq!(headers["x-api-version"], "1.0.0");
                        match headers["authorization"].as_str() {
                            "Bearer fixture-old" => {
                                network_stale.fetch_add(1, Ordering::Relaxed);
                                ("401 Unauthorized", json!({}))
                            }
                            "Bearer fixture-new" => {
                                // Even the first GET with the rotated pair must find it durably staged.
                                let (_, info) = load_pairing_state(&store).unwrap();
                                assert_eq!(info.access_token, "fixture-new");
                                assert_eq!(info.refresh_token, "fixture-next");
                                assert_eq!(info.extra["keep"], "fixture metadata");
                                (
                                    "200 OK",
                                    json!({"vm_list": [{"vm_id":"fixture-vm","vm_auth_token":"fixture-vm-token"}]}),
                                )
                            }
                            _ => panic!("unexpected access bearer"),
                        }
                    }
                    "POST /device_token/refresh HTTP/1.1" => {
                        network_refreshes.fetch_add(1, Ordering::Relaxed);
                        assert_eq!(
                            headers["authorization"],
                            "Bearer hatch_refresh:fixture-rotate"
                        );
                        assert_eq!(headers["content-type"], "application/json");
                        assert_eq!(
                            serde_json::from_slice::<serde_json::Value>(&input).unwrap(),
                            json!({"device_id":"homelink-abcdef", "sdk_token":"fixture-sdk"})
                        );
                        match outcome {
                            RefreshReply::Disconnect => continue,
                            RefreshReply::Unauthorized => ("401 Unauthorized", json!({})),
                            RefreshReply::Rotated | RefreshReply::FailLocalRename => {
                                if matches!(outcome, RefreshReply::FailLocalRename) {
                                    std::fs::rename(
                                        store.join("pairing.json"),
                                        store.join("fixture-saved"),
                                    )
                                    .unwrap();
                                    std::fs::create_dir(store.join("pairing.json")).unwrap();
                                }
                                (
                                    "200 OK",
                                    json!({"payload": {"access_token":"fixture-new","refresh_token":"fixture-next"}}),
                                )
                            }
                        }
                    }
                    _ => panic!("unexpected request"),
                };
                let body = output.to_string();
                let response = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });
        Self {
            origin,
            gets,
            stale_gets,
            refreshes,
            task,
        }
    }

    async fn discover(&self, path: &Path) -> Result<Vec<MuseVmInfo>, BackendError> {
        fetch_vms_with_refresh(
            &muse_http_client(),
            path,
            Some("fixture-sdk"),
            |_| self.origin.clone(),
            &mut None,
        )
        .await
        .map(|(_, _, vms)| vms)
    }
}

#[tokio::test]
async fn aliased_store_rotates_once_and_waiter_reuses_durable_pair() {
    let store = fixture_store();
    let alias = tempfile::tempdir().unwrap();
    let linked = alias.path().join("same-store");
    symlink(store.path(), &linked).unwrap();
    let provider = FixtureProvider::start(store.path().into(), RefreshReply::Rotated).await;
    let lock = lock_pairing(store.path()).await.unwrap();
    let waiting = async {
        tokio::time::timeout(Duration::from_secs(2), async {
            while provider.stale_gets.load(Ordering::Relaxed) < 2 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap();
        drop(lock);
    };
    let (a, b, ()) = tokio::join!(
        provider.discover(store.path()),
        provider.discover(&linked),
        waiting
    );
    assert_eq!(a.unwrap()[0].vm_id, "fixture-vm");
    assert_eq!(b.unwrap()[0].vm_id, "fixture-vm");
    assert_eq!(provider.refreshes.load(Ordering::Relaxed), 1);
    assert!(!store.path().join("pairing.pending").exists());
    for name in ["pairing.json", ".owner.lock"] {
        assert_eq!(
            std::fs::metadata(store.path().join(name))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[tokio::test]
async fn refresh_401_preserves_original_pairing_bytes() {
    let store = fixture_store();
    let path = store.path().join("pairing.json");
    let before = std::fs::read(&path).unwrap();
    let provider = FixtureProvider::start(store.path().into(), RefreshReply::Unauthorized).await;
    assert!(matches!(
        provider.discover(store.path()).await,
        Err(BackendError::Auth(_))
    ));
    assert_eq!(std::fs::read(&path).unwrap(), before);
    assert!(!store.path().join("pairing.pending").exists());
    assert_eq!(provider.refreshes.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn lost_refresh_response_does_not_retry_post() {
    let store = fixture_store();
    let provider = FixtureProvider::start(store.path().into(), RefreshReply::Disconnect).await;
    for _ in 0..2 {
        assert!(matches!(
            provider.discover(store.path()).await,
            Err(BackendError::Unavailable(_))
        ));
    }
    assert_eq!(provider.refreshes.load(Ordering::Relaxed), 1);
    assert!(store.path().join("pairing.pending").is_file());
}

#[tokio::test]
async fn failed_persistence_blocks_audio_admission_and_another_refresh() {
    let store = fixture_store();
    let provider = FixtureProvider::start(store.path().into(), RefreshReply::FailLocalRename).await;
    assert!(matches!(
        provider.discover(store.path()).await,
        Err(BackendError::Unavailable(_))
    ));
    std::fs::remove_dir(store.path().join("pairing.json")).unwrap();
    std::fs::rename(
        store.path().join("fixture-saved"),
        store.path().join("pairing.json"),
    )
    .unwrap();
    assert!(matches!(
        provider.discover(store.path()).await,
        Err(BackendError::Unavailable(_))
    ));
    assert_eq!(provider.refreshes.load(Ordering::Relaxed), 1);
    assert_eq!(provider.stale_gets.load(Ordering::Relaxed), 2);
    assert_eq!(
        std::fs::metadata(store.path().join("pairing.pending"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
}

#[test]
fn passive_read_does_not_create_lock_and_rejects_public_files() {
    let store = fixture_store();
    assert!(load_pairing_state(store.path()).is_ok());
    assert!(!store.path().join(".owner.lock").exists());
    std::fs::set_permissions(
        store.path().join("pairing.json"),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    assert!(load_pairing_state(store.path()).is_err());
}

#[test]
fn requires_exact_sdk_node_id_shape() {
    for value in ["gadget-000abc", "homelink-abcdef"] {
        assert!(valid_paired_node_id(value));
    }
    for value in [
        "hatch-link:02:00:00:00:00:01",
        " homelink-abcdef",
        "-abcdef",
        "gadget-ABCD12",
        "gadget-abcdef0",
    ] {
        assert!(!valid_paired_node_id(value));
    }
}

mod standby;
