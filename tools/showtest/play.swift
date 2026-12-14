// Play only while the verifier renews its short lease. Never change system
// sound settings. Refuse an unbound, changed or unavailable device.
import AVFAudio
import Darwin
import Foundation

func run() throws {
    guard CommandLine.arguments.count == 2, let device = readLine(), !device.isEmpty,
          let text = readLine(), let level = Float(text), level > 0, level <= 0.12 else { exit(2) }
    let url = URL(fileURLWithPath: CommandLine.arguments[1])
    let player = try AVAudioPlayer(contentsOf: url)
    player.currentDevice = device
    player.volume = level
    guard player.duration > 0, player.duration <= 9,
          player.prepareToPlay(), player.currentDevice == device else { exit(3) }
    print("READY")
    fflush(stdout)
    func lease() -> Bool {
        var fd = pollfd(fd: STDIN_FILENO, events: Int16(POLLIN), revents: 0)
        var token: UInt8 = 0
        return poll(&fd, 1, 150) == 1 && read(STDIN_FILENO, &token, 1) == 1 && token == 1
    }
    guard lease(), player.currentDevice == device, player.play() else { exit(4) }
    while player.isPlaying {
        guard lease(), player.currentDevice == device, player.volume <= 0.12001 else {
            player.stop()
            exit(5)
        }
    }
}
do { try run() } catch { exit(6) }
