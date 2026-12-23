"""Exercise the recorder without a display, emulator, or compiled harness."""
import json
import os
from pathlib import Path
import runpy
import subprocess
import tempfile
import types
import unittest
from unittest.mock import patch

rec = types.SimpleNamespace(**runpy.run_path(str(Path(__file__).with_name("tui-record.py"))))


class RecordingTests(unittest.TestCase):
    def test_typing_is_one_reply_with_a_change_in_speed(self):
        prompt, *packets = rec.typing()
        self.assertEqual(prompt[1], "prompt")
        self.assertTrue(all(p[1:4] == ["say", "--partial", "--"] for p in packets[:-1]))
        self.assertEqual(packets[-1][1:3], ["say", "--"])
        self.assertGreater(packets[0][0], packets[len(packets) // 2][0])
        self.assertGreater(packets[-1][0], packets[len(packets) // 2][0])
        paragraphs = "".join(p[-1] for p in packets).split("\n\n")
        self.assertEqual(len(paragraphs), 3)
        self.assertTrue(paragraphs[-1].endswith("gentler rhythm."))

    def test_replay_absorbs_dispatch_cost_but_never_banks_late_ticks(self):
        clock = 0
        starts = []

        def sleep(delta):
            nonlocal clock
            self.assertGreaterEqual(delta, 0)
            clock += delta

        def send(verb, cost):
            starts.append(round(clock * 1000))
            sleep(cost)

        rec.replay([[100, "a", 0.02], [100, "b", 0.15], [100, "c", 0], [100, "d", 0]],
                   send, lambda: clock, sleep)
        self.assertEqual(starts, [100, 200, 350, 450])

    def test_scripts_are_validated_before_launch(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "steps.json"
            for steps in [rec.typing(), rec.scroll(), [[0, "type", "hello world"]]]:
                path.write_text(json.dumps(steps))
                self.assertEqual(rec.read_steps(path), steps)
            for bad in [[], {}, [[]], [[-1, "say"]], [[True, "say"]], [[1, "key", 3]],
                        [[100, "snapshot", "x.svg"]], [[0, "unknown"]]]:
                path.write_text(json.dumps(bad))
                with self.assertRaises(ValueError):
                    rec.read_steps(path)

    @patch.dict(os.environ, DISPLAY=":42", RUSTBUCKET_CONFIG_DIR="/personal")
    @patch("subprocess.run", return_value=subprocess.CompletedProcess([], 1, "no display"))
    def test_failed_capture_leaves_previous_video_intact(self, run):
        with tempfile.TemporaryDirectory() as tmp:
            output = Path(tmp) / "demo.mp4"
            output.write_bytes(b"previous")
            with self.assertRaisesRegex(RuntimeError, "no display"):
                rec.record("kitty", "rustbucket", rec.typing(), output)
            self.assertEqual(list(Path(tmp).iterdir()), [output])
            self.assertEqual(output.read_bytes(), b"previous")
            self.assertEqual(run.call_args.args[0][0], "xvfb-run")
            env = run.call_args.kwargs["env"]
            self.assertNotIn("DISPLAY", env)
            self.assertNotIn("RUSTBUCKET_CONFIG_DIR", env)


if __name__ == "__main__":
    unittest.main()
