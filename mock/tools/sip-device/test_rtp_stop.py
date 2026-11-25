import shutil
import socket
import sys
import tempfile
import time
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent))
from sip_device_mock import DeviceConfig, RtpSender


class Receiver:
    """收一路 RTP，记下每个包相对**第一个包**的到达时刻。"""

    def __init__(self):
        self._socket = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self._socket.bind(("127.0.0.1", 0))
        self._socket.settimeout(0.1)
        self.arrivals = []

    @property
    def port(self):
        return self._socket.getsockname()[1]

    def receive(self, seconds, until=None):
        """收 `seconds` 秒；给了 `until` 时，它一旦返回真就提前结束。"""
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            try:
                self._socket.recv(2048)
            except socket.timeout:
                continue
            now = time.monotonic()
            self.arrivals.append(now)
            if until is not None and until():
                return now
        return None

    @property
    def spans(self):
        return [at - self.arrivals[0] for at in self.arrivals] if self.arrivals else []

    def close(self):
        self._socket.close()


@unittest.skipUnless(shutil.which("ffmpeg"), "ffmpeg is required")
class RtpStopTests(unittest.TestCase):
    """`--rtp-stop-file`：文件出现后不再发包；不设置时一直推。两种情况下 stop() 都收得干净。"""

    def start(self, stop_file=None):
        cfg = DeviceConfig()
        cfg.rtp_stop_file = stop_file
        sender = RtpSender(cfg)
        receiver = Receiver()
        if not sender.start("127.0.0.1", receiver.port, 0x1234):
            receiver.close()
            self.skipTest("ffmpeg with an H.264 encoder is required")
        self.addCleanup(receiver.close)
        self.addCleanup(sender.stop)
        return sender, receiver

    def test_sender_stops_once_the_stop_file_appears(self):
        with tempfile.TemporaryDirectory() as temp:
            stop_file = Path(temp) / "stop"
            _sender, receiver = self.start(str(stop_file))
            # ffmpeg 的 PS 复用器是攒够一批才写一次管道的（大约每秒一批），所以先等到有几包。
            touched = receiver.receive(15, until=lambda: len(receiver.arrivals) >= 4)
            self.assertIsNotNone(touched, "no media was sent at all")
            stop_file.touch()
            receiver.receive(3)
            late = [at - touched for at in receiver.arrivals if at > touched]
            # 截止之后最多再来已经在路上的那一批，之后不再有包。
            self.assertLessEqual(max(late, default=0.0), 1.3, "packets kept arriving after the stop file")
            self.assertLessEqual(len(late), 8, "packets kept arriving after the stop file")

    def test_sender_keeps_sending_without_a_stop_file(self):
        _sender, receiver = self.start()
        receiver.receive(3.5)
        self.assertGreaterEqual(len(receiver.arrivals), 4, "no media was sent at all")
        self.assertGreaterEqual(max(receiver.spans), 1.8, "media stopped although no stop file was set")


if __name__ == '__main__':
    unittest.main()
