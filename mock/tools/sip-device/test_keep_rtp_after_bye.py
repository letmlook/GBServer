import unittest
from unittest.mock import MagicMock, patch

from sip_device_mock import DeviceConfig, SipDeviceMock


def invite(call_id, ssrc, port):
    return (f"INVITE sip:channel@127.0.0.1 SIP/2.0\r\n"
            f"Via: SIP/2.0/UDP 127.0.0.1:5060;branch=z9hG4bK{call_id}\r\n"
            f"From: <sip:platform@127.0.0.1>;tag=from{call_id}\r\n"
            f"To: <sip:channel@127.0.0.1>\r\nCall-ID: {call_id}\r\n"
            f"CSeq: 1 INVITE\r\n\r\ns=Playback\r\nc=IN IP4 127.0.0.1\r\n"
            f"m=video {port} RTP/AVP 96\r\ny={ssrc}\r\n")


class KeepRtpAfterByeTests(unittest.IsolatedAsyncioTestCase):
    """`--keep-rtp-after-bye`：不认 BYE 的设备 —— 照常回 200 OK，但继续推流。"""

    async def bye(self, keep_pushing):
        with patch("sip_device_mock.RtpSender") as sender:
            first = MagicMock()
            sender.side_effect = [first]
            config = DeviceConfig(send_rtp=True, auto_bye_secs=0, keep_rtp_after_bye=keep_pushing)
            device = SipDeviceMock(config, ("127.0.0.1", 5060))
            device.transport = MagicMock()
            device.transport.get_extra_info.return_value = ("127.0.0.1", 15060)
            await device._on_invite(invite("one", "1200000001", 30001), ("127.0.0.1", 5060))
            tag = device._invite_state["one"]["to_tag"]
            bye = (f"BYE sip:channel@127.0.0.1 SIP/2.0\r\n"
                   f"From: <sip:platform@127.0.0.1>;tag=fromone\r\n"
                   f"To: <sip:channel@127.0.0.1>;tag={tag}\r\n"
                   f"Call-ID: one\r\nCSeq: 2 BYE\r\n\r\n")
            await device._on_bye(bye, ("127.0.0.1", 5060))
            reply = device.transport.sendto.call_args[0][0].decode()
            return first, reply

    async def test_a_device_that_ignores_bye_answers_200_and_keeps_pushing(self):
        first, reply = await self.bye(True)
        self.assertTrue(reply.startswith("SIP/2.0 200 OK"), reply[:60])
        first.stop.assert_not_called()

    async def test_a_normal_device_stops_pushing_on_bye(self):
        first, reply = await self.bye(False)
        self.assertTrue(reply.startswith("SIP/2.0 200 OK"), reply[:60])
        first.stop.assert_called_once()


if __name__ == '__main__':
    unittest.main()
