import unittest
from unittest.mock import Mock
from jt1078_terminal_mock import Jt1078TerminalMock


class AuthenticationTest(unittest.TestCase):
    def test_successful_registration_authenticates_with_issued_code(self):
        terminal = Jt1078TerminalMock(('127.0.0.1', 60000), 0, bytes(6), 'test')
        terminal._send = Mock()
        terminal._handle_register_ack({'body': b'\x00\x01\x00secret'})
        terminal._send.assert_called_once_with(0x0102, b'secret')

    def test_failed_registration_does_not_authenticate(self):
        terminal = Jt1078TerminalMock(('127.0.0.1', 60000), 0, bytes(6), 'test')
        terminal._send = Mock()
        terminal._handle_register_ack({'body': b'\x00\x01\x01'})
        terminal._send.assert_not_called()


if __name__ == '__main__':
    unittest.main()
