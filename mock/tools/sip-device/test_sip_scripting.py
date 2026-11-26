"""模拟器的信令编排接口：把收到的报文记成日志、把脚本写好的报文发给平台。

运行脚本靠这两个接口在真实 ZLM 面前编排设备侧的信令，比如设备主动 INVITE 平台再 CANCEL 它。
"""
import pathlib
import tempfile
import unittest
from unittest.mock import MagicMock

from sip_device_mock import (
    DeviceConfig,
    SipCommandWatcher,
    SipDeviceMock,
    append_rx_journal,
    normalize_sip_command,
)


class SipCommandTests(unittest.TestCase):
    def test_a_scripted_message_is_sent_with_crlf_and_a_closing_blank_line(self):
        # 脚本里按普通文本写：LF 行尾、行尾多余空白、没有结尾空行。
        text = ("INVITE sip:34020000001310000001@127.0.0.1 SIP/2.0   \n"
                "Via: SIP/2.0/UDP device:5060;branch=z9hG4bKone\n"
                "CSeq: 1 INVITE\n"
                "\n"
                "v=0\n")
        self.assertEqual(
            normalize_sip_command(text),
            b"INVITE sip:34020000001310000001@127.0.0.1 SIP/2.0\r\n"
            b"Via: SIP/2.0/UDP device:5060;branch=z9hG4bKone\r\n"
            b"CSeq: 1 INVITE\r\n\r\nv=0\r\n\r\n",
        )

    def test_messages_in_the_directory_are_sent_in_name_order_once(self):
        sent = []
        with tempfile.TemporaryDirectory() as temp:
            directory = pathlib.Path(temp)
            (directory / "02-cancel.sip").write_text("CANCEL sip:x SIP/2.0\r\nCSeq: 1 CANCEL\r\n\r\n")
            (directory / "01-invite.sip").write_text("INVITE sip:x SIP/2.0\r\nCSeq: 1 INVITE\r\n\r\n")
            (directory / "notes.txt").write_text("not a message")
            watcher = SipCommandWatcher(str(directory), sent.append)
            self.assertEqual(watcher.drain(), 2)
            self.assertEqual(watcher.drain(), 0, "a message must not be sent twice")
            self.assertEqual(
                sorted(path.name for path in directory.iterdir()),
                ["01-invite.sip.sent", "02-cancel.sip.sent", "notes.txt"],
            )
        self.assertTrue(sent[0].startswith(b"INVITE "), sent[0][:20])
        self.assertTrue(sent[1].startswith(b"CANCEL "), sent[1][:20])


class RxJournalTests(unittest.TestCase):
    def test_every_received_message_is_appended_after_a_marker_line(self):
        with tempfile.TemporaryDirectory() as temp:
            journal = pathlib.Path(temp) / "rx.log"
            append_rx_journal(str(journal), "SIP/2.0 100 Trying\r\nCSeq: 1 INVITE\r\n\r\n")
            append_rx_journal(str(journal), "SIP/2.0 487 Request Terminated\r\nCSeq: 1 INVITE\r\n\r\n")
            # 按原样读：通用换行读取会把 CRLF 归一成 LF。
            with journal.open(encoding="utf-8", newline="") as handle:
                text = handle.read()
        self.assertRegex(
            text,
            r"\A<<< \d+\nSIP/2\.0 100 Trying\r\nCSeq: 1 INVITE\r\n\r\n\n"
            r"<<< \d+\nSIP/2\.0 487 Request Terminated\r\nCSeq: 1 INVITE\r\n\r\n\n\Z",
        )


class MockWiringTests(unittest.IsolatedAsyncioTestCase):
    async def test_a_received_message_is_journalled_and_a_scripted_one_is_sent(self):
        with tempfile.TemporaryDirectory() as temp:
            directory = pathlib.Path(temp)
            journal = directory / "rx.log"
            (directory / "commands").mkdir()
            config = DeviceConfig(
                rx_journal=str(journal), sip_command_dir=str(directory / "commands"),
            )
            device = SipDeviceMock(config, ("127.0.0.1", 5060))
            device.transport = MagicMock()

            device.datagram_received(
                b"SIP/2.0 481 Call/Transaction Does Not Exist\r\nCSeq: 1 CANCEL\r\n\r\n",
                ("127.0.0.1", 5060),
            )
            self.assertIn("SIP/2.0 481", journal.read_text())

            (directory / "commands" / "01-bye.sip").write_text("BYE sip:x SIP/2.0\r\nCSeq: 2 BYE\r\n\r\n")
            await device._sip_command_loop_once()
            device.transport.sendto.assert_called_once_with(
                b"BYE sip:x SIP/2.0\r\nCSeq: 2 BYE\r\n\r\n", ("127.0.0.1", 5060),
            )

    async def test_a_received_message_is_not_journalled_unless_asked(self):
        device = SipDeviceMock(DeviceConfig(), ("127.0.0.1", 5060))
        device.transport = MagicMock()
        device.datagram_received(b"SIP/2.0 481 x\r\n\r\n", ("127.0.0.1", 5060))
        await device._sip_command_loop_once()
        device.transport.sendto.assert_not_called()


if __name__ == "__main__":
    unittest.main()
