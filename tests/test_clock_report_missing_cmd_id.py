import asyncio
import unittest

from freefall.clock import ActionTiming, SessionClock
from freefall.config import Config
from freefall.server.dispatch import SessionBrain, WireSink
from freefall.types import Frame


class _DummyRing:
    def newest(self):
        return Frame(b"\xff\xd8\xff\xd9", 100, 100, 1.0, seq=1)


class _DummySession:
    def __init__(self):
        self.clock = SessionClock()
        self.local = False
        self.mode = "background"
        self.platform = "windows"
        self.state = {}
        self.serial = 0
        self.cmd_id = None
        self.sent_cmd_id = None
        self.ring = _DummyRing()
        self.emitted = []

    async def emit(self, kind, **kw):
        self.emitted.append((kind, kw))


class ClockReportMissingCmdIdTests(unittest.TestCase):
    def test_report_updates_skips_timings_without_cmd_id(self):
        async def run():
            s = _DummySession()
            brain = SessionBrain(
                provider=None,
                ring=s.ring,
                executor=WireSink(s),
                decider=None,
                gate=None,
                config=Config(dry_run=False),
                clock=s.clock,
            )
            no_id = ActionTiming(1, 1, 'type "long"', 1.0, 1.0, 1.0, 1.0, 1.0)
            no_id.dispatched_t = 1.1
            no_id.app_response_t = 1.2
            brain.timings.append(no_id)

            with_id = ActionTiming(1, 2, "click 10 10", 1.0, 1.0, 1.0, 1.0, 1.0)
            with_id.dispatched_t = 1.2
            with_id.app_response_t = 1.3
            with_id.extra["cmd_id"] = "c_000000000001"
            brain.timings.append(with_id)

            await brain.report_updates()
            self.assertEqual(len(s.emitted), 1)
            self.assertEqual(s.emitted[0][0], "clock.report")
            self.assertEqual(s.emitted[0][1]["cmd_id"], "c_000000000001")

        asyncio.run(run())


if __name__ == "__main__":
    unittest.main()
