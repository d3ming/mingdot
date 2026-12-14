"""No audio, hardware, network or household services needed for these tests."""

from datetime import datetime
import json
import os
from pathlib import Path
from tempfile import TemporaryDirectory
import time
import unittest
from unittest.mock import Mock, patch

from show_regression import POLICY, bridge_metrics, native_metrics, private_json
from show_room import acoustic, BridgeEvents, Monitor, permit, Stop, PACIFIC, hardware_gates
from show_wake import consented_samples, encoder_source, score


class Gates(unittest.TestCase):
    def test_baseline_uses_real_pcm_and_unknown_path_is_blocked(self):
        with TemporaryDirectory() as folder:
            directory = Path(folder)
            client = directory / "mingdot.go"
            encoder = "func encodePCM(dst []byte, samples []int16) {\n    dst[0]=7\n}"
            client.write_text("encodePCM(frame[1:], f.Samples)\n" + encoder)
            self.assertIn(encoder, encoder_source(directory))
            client.write_text("unknown(frame)\n" + encoder)
            with self.assertRaises(ValueError):
                encoder_source(directory)
            (directory / "wake.go").write_text("package mingdot")
            with self.assertRaises(ValueError):
                encoder_source(directory)
            client.write_text("wake.encode(frame[1:], f.Samples, f.At)")
            self.assertEqual(encoder_source(directory), "package main")

    def test_wake_floor_needs_enough_samples(self):
        self.assertFalse(score([18, 20])["pass"])
        self.assertFalse(score([1, 1])["pass"])
        self.assertTrue(score([19, 20])["pass"])

    def test_incomplete_or_early_bridge_is_red(self):
        output = """test fixture::show_pcm_regression ... ok
test fixture::show_pause_holds_speaking_and_pcm_discards_old_answer_and_keeps_uplink ... ok
SHOW_LOOP=[[250,600]]
fixture resumed_to_speaking_ms=2000"""
        result = bridge_metrics(output, 1)
        self.assertEqual(result["trigger_to_listening"]["p95_ms"], 0.25)
        self.assertEqual(result["reply_delay"]["status"], "fail")
        self.assertEqual(bridge_metrics(output, 2)["first_audio"]["status"], "fail")
        self.assertEqual(
            bridge_metrics(output.replace("2000", "2020"), 1)["reply_delay"]["status"], "pass"
        )
        self.assertEqual(bridge_metrics("", 0)["admission_teardown"]["status"], "fail")

    def test_native_checks_need_measurement_and_actual_tests(self):
        sample = """
--- PASS: TestNearVoiceDrainsJustTheReplyAndKeepsTheMic (0.01s)
--- PASS: TestVoicedOnsetSurvivesBargeAndClearsAfterUse (0.01s)
--- PASS: TestSpeechWindowRejectsNoiseAndStaleVotes (0.01s)
--- PASS: TestOnsetBoundedAndPrivacyWins (0.01s)
--- PASS: TestInterruptClearsUnconfirmedSpeech (0.01s)
--- PASS: TestWeakHighHarmonicDoesNotHideSpeechFundamental (0.01s)
--- PASS: TestPostAECSilenceEchoAndDoubleTalkRemainEvidenceOnly (0.01s)
--- PASS: TestCancellerNearOverEchoStreakAndHold (0.01s)
SHOW MOCK PASS"""
        for extra, expected in (
            ("", "fail"),
            ("SHOW_DRAIN_US=150000", "fail"),
            ("SHOW_DRAIN_US=12000", "pass"),
            ("SHOW_DRAIN_US=11\n--- FAIL: other", "fail"),
        ):
            self.assertEqual(native_metrics(sample + extra)["barge_in"]["status"], expected)

    def test_private_config_and_no_implicit_voice_consent(self):
        with TemporaryDirectory() as folder:
            directory = Path(folder)
            p = directory / "consent.json"
            p.write_text('{"explicit_owner_consent":false}')
            p.chmod(0o644)
            with self.assertRaises(PermissionError):
                private_json(p)
            p.chmod(0o600)
            with self.assertRaises(PermissionError):
                list(consented_samples(directory, time.time()))
            self.assertEqual(list(consented_samples(None, time.time())), [])


class AcousticSafety(unittest.TestCase):
    def setUp(self):
        self.now = datetime(2026, 12, 14, 13, 0, tzinfo=PACIFIC).timestamp()
        self.hashes = {"bridge_binary": "fixture"}
        self.plan = dict(
            owner_approved=True,
            lead_released=True,
            target="show",
            trial="trial-one",
            operator="test",
            speaker_uid="fixture",
            voice="Samantha",
            alias="hey_meta",
            scenario="wake",
            candidate=self.hashes,
            start=self.now - 60,
            end=self.now + 60,
            gain=0.06,
            calibrated_cap=0.08,
            distance_m=1,
            measured_dba=50,
            ambient_dba=40,
            show_step=8,
            system_volume=25,
        )
        self.state = dict(
            trial="trial-one",
            at=self.now,
            abort=False,
            other_call=False,
            household_clear=True,
            operator_present=True,
            speaker_ready=True,
            local_stop_ready=True,
            quiet_hours_clear=True,
            speaker_uid="fixture",
            system_volume=25,
            show_step=8,
            bridge_hash="fixture",
        )

    def test_no_release_no_playback_or_ssh(self):
        with patch("show_room.subprocess.Popen") as start:
            render = Mock()
            args = Mock()
            self.assertEqual(
                acoustic({}, self.hashes, render, args, "unused")["room"]["status"], "blocked"
            )
            render.assert_not_called()
            args.assert_not_called()
            start.assert_not_called()

    def test_each_guard_fails_closed(self):
        permit(self.plan, self.state, self.hashes, self.now)
        for key, value in (
            ("gain", 0.09),
            ("gain", float("nan")),
            ("calibrated_cap", 0.15),
            ("measured_dba", 65),
            ("operator", ""),
            ("owner_approved", False),
            ("lead_released", False),
            ("target", "dot"),
            ("candidate", {}),
            ("end", self.now),
            ("scenario", "arbitrary"),
        ):
            with self.subTest(key=key), self.assertRaises(Stop):
                permit({**self.plan, key: value}, self.state, self.hashes, self.now)
        for key, value in self.state.items():
            with self.subTest(key=key), self.assertRaises(Stop):
                permit(
                    self.plan,
                    {**self.state, key: not value if isinstance(value, bool) else "changed"}
                    if key != "at"
                    else {**self.state, key: self.now - 2},
                    self.hashes,
                    self.now,
                )
        late = self.now + 9 * 3600
        with self.assertRaises(Stop):
            permit(
                {**self.plan, "start": late - 5, "end": late + 300},
                {**self.state, "at": late},
                self.hashes,
                late,
            )

    def test_unexpected_wake_and_early_response_abort(self):
        m = Monitor.__new__(Monitor)
        m.plan = self.plan
        m.wake = m.listen = m.speak = None
        m.phase = "idle"
        m.arm_at = 1
        for bad in (
            "wake accepted phrase=hey_meta",
            "tap accepted",
            "bridge state state=connecting",
            "mic gate blocked=true",
        ):
            with self.assertRaises(Stop):
                m.event(2, bad)
        m.phase = "wake"
        with self.assertRaises(Stop):
            m.event(2, "wake accepted phrase=hello_meta")
        m.event(2, "wake accepted phrase=hey_meta")
        with self.assertRaises(Stop):
            m.event(2.2, "wake accepted phrase=hey_meta")
        m.phase = "question"
        with self.assertRaises(Stop):
            m.event(3, "bridge state state=speaking")
        m.phase = "answer"
        m.event(5, "bridge state state=speaking")
        self.assertEqual(m.speak, 5)

    def test_interrupt_requires_fresh_speech_playback_and_explicit_end(self):
        m = Monitor.__new__(Monitor)
        m.plan = {"scenario": "interrupt"}
        m.wake, m.listen, m.speak = 1, 2, 3
        m.phase = "answer"
        m.action = m.next_epoch = None
        m.local_only = m.listening_again = m.next_playback = False
        m.event(4, "local playback fenced action=1 generation=21 flush_us=7")
        for text in (
            "reply interrupt result status=call_closed",
            "bridge state state=idle",
            "local playback fenced action=2 generation=21",
        ):
            with self.assertRaises(Stop):
                m.event(4.1, text)
        m.event(4.2, "reply interrupt result status=local_only")
        m.event(4.3, "bridge state state=listening")
        m.phase = "followup"
        with self.assertRaises(Stop):
            m.event(5, "next speech accepted generation=22 epoch=3")
        m.event(5, "next speech accepted generation=21 epoch=3")
        with self.assertRaises(Stop):
            m.event(8, "post-interrupt playback generation=21 epoch=2")
        m.event(8, "post-interrupt playback generation=21 epoch=3")
        m.phase = "teardown"
        m.event(9, "local playback fenced action=2 generation=21 flush_us=5")
        self.assertTrue(m.next_playback and m.action == 2)

    def test_interrupt_bridge_requires_same_call_until_explicit_end(self):
        with TemporaryDirectory() as folder:
            path = Path(folder) / "events"
            path.touch()
            b = BridgeEvents(path, "hello_meta")
            b.event("realtime voice call is live reply_pause=true", True)
            b.event("Voice call started source=wakeword keyword=hello_meta", True)
            with self.assertRaises(Stop):
                b.event("Voice call stopped reason=reply_interrupted", True)
            b.event("Reply interrupted; microphone still active", True)
            with self.assertRaises(Stop):
                b.event("Voice call stopped reason=trigger_stop:wakeword", True)
            b.event("Interrupted call accepted next speech", True)
            with self.assertRaises(Stop):
                b.event("Voice call stopped reason=remote_end", True)
            with self.assertRaises(Stop):
                b.event("realtime voice call is live reply_pause=true", True)
            b.event("Voice call stopped reason=trigger_stop:wakeword", True)
            self.assertTrue(b.resumed and b.stopped)

    def test_correlate_new_bridge_lines_only(self):
        with TemporaryDirectory() as folder:
            path = Path(folder) / "events"
            path.write_text("Failed to start call HTTP 502\n")
            b = BridgeEvents(path, "hey_meta")
            b.poll(False)
            with self.assertRaises(Stop):
                b.event("Failed to start call", True)
            with self.assertRaises(Stop):
                b.event("HTTP 502", True)
            with self.assertRaises(Stop):
                b.event("realtime voice call is live reply_pause=true", False)
            with path.open("a") as f:
                f.write(
                    'realtime voice call is live reply_pause=true\nVoice call started source="wakeword" keyword="hey_meta"\n'
                )
            b.poll(True)
            self.assertTrue(b.admitted and b.started)
            with self.assertRaises(Stop):
                b.event("Voice call started", True)
            b.event("Voice call stopped", True)
            self.assertTrue(b.stopped)
            path.write_text("")
            with self.assertRaises(Stop):
                b.poll(True)

    def test_private_receipts_evaluate_each_physical_gate_and_condition(self):
        with TemporaryDirectory() as folder:
            cfg = {"proof": Path(folder)}

            def receipt(alias, scenario, i, **attrs):
                key = f"{alias}-{scenario}-{i}"
                row = dict(
                    candidate=self.hashes,
                    policy=POLICY,
                    trial=key,
                    scenario=scenario,
                    alias=alias,
                    at=time.time(),
                    status="pass",
                    clean_end=True,
                    action=2,
                    same_call_next_turn=scenario == "interrupt",
                    barges=int(scenario == "barge"),
                    trigger_to_listening_ms=500,
                    first_audio_ms=5000,
                    quiet_lower_bound_ms=2090,
                    measured_drain_ms=89,
                    distance_m=1 + i % 2,
                    measured_dba=50,
                    ambient_dba=38,
                )
                row.update(attrs)
                file = Path(folder) / (key + ".json")
                file.write_text(json.dumps(row))
                file.chmod(0o600)

            for alias in ("hey_meta", "hello_meta"):
                for i in range(20):
                    receipt(alias, "wake", i)
            for scenario in ("barge", "endpoint", "negative", "interrupt"):
                receipt("hey_meta", scenario, 0)
            gates = hardware_gates(cfg, self.hashes)
            self.assertTrue(all(r["status"] == "pass" for r in gates.values()))
            self.assertEqual(len(gates["room_hey_meta"]["by_condition"]), 2)
            receipt("hey_meta", "interrupt", 1, same_call_next_turn=False)
            self.assertEqual(hardware_gates(cfg, self.hashes)["room_interrupt"]["status"], "fail")
            receipt("hey_meta", "barge", 1, measured_drain_ms=155)
            receipt("hey_meta", "endpoint", 1, quiet_lower_bound_ms=2000)
            receipt("hey_meta", "negative", 1, status="fail")
            receipt("hello_meta", "wake", 0, status="fail")
            receipt("hello_meta", "wake", 1, status="fail")
            gates = hardware_gates(cfg, self.hashes)
            for name in ("room_barge", "room_endpoint", "room_negative", "room_hello_meta"):
                self.assertEqual(gates[name]["status"], "fail")

    def test_session_uses_earlier_screen_or_audio_and_releases_monitor(self):
        import show_room

        monitor = Mock()
        monitor.wake = 1
        monitor.listen = 1.5
        monitor.offset = 0
        monitor.speak = 4.05
        monitor.barges = 0
        monitor.action = 2
        monitor.tick.return_value = {"clock_uncertainty_ms": 50}
        monitor.timing = dict(
            ended_ms=5000, listening_ms=500, first_audible_play_ms=3200, wake_ms=1000
        )
        with (
            patch("show_room.Monitor", return_value=monitor),
            patch("show_room.time.monotonic", return_value=2),
            patch("show_room.stop_child") as close,
        ):
            row = show_room.trial({}, {"scenario": "endpoint"}, {}, ["a", "b", "c"], None, None)
            self.assertEqual(row["status"], "fail")
            self.assertLessEqual(row["quiet_lower_bound_ms"], 2000)
            close.assert_called_once_with(monitor.proc)

    def test_wrong_or_stale_evidence_never_promotes(self):
        with TemporaryDirectory() as folder:
            cfg = {"proof": Path(folder)}
            path = Path(folder) / "old.json"
            for hashes, at in ((self.hashes, 0), ({}, time.time())):
                path.write_text(json.dumps(dict(candidate=hashes, at=at)))
                os.chmod(path, 0o600)
                self.assertEqual(hardware_gates(cfg, self.hashes)["room"]["status"], "blocked")


if __name__ == "__main__":
    unittest.main()
