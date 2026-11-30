use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResponseClass {
    Provisional,
    Success,
    Redirection,
    ClientError,
    ServerError,
    GlobalError,
}

impl ResponseClass {
    pub fn from_code(code: u16) -> Self {
        match code {
            100..=199 => Self::Provisional,
            200..=299 => Self::Success,
            300..=399 => Self::Redirection,
            400..=499 => Self::ClientError,
            500..=599 => Self::ServerError,
            600..=699 => Self::GlobalError,
            _ => Self::ClientError,
        }
    }

    pub fn is_success(&self) -> bool {
        matches!(self, Self::Success)
    }

    pub fn is_error(&self) -> bool {
        matches!(
            self,
            Self::ClientError | Self::ServerError | Self::GlobalError
        )
    }

    pub fn is_final(&self) -> bool {
        !matches!(self, Self::Provisional)
    }
}

/// SIP 状态码（RFC 3261 §7.2）：原样保存数值，登记过的码另有具名常量。
///
/// 这里曾是一个有限枚举，不认识的码一律回退成 `BadRequest`：设备回 423 / 494 这类码时
/// 平台记下的是「Bad Request」，平台自己生成未登记的码时线路上发出去的也是 400。
/// RFC 3261 §7.2 要求接收方接受任何状态码、只按类别解释，所以数值不能被改写。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StatusCode(pub u16);

impl StatusCode {
    pub const TRYING: Self = Self(100);
    pub const RINGING: Self = Self(180);
    pub const CALL_IS_BEING_FORWARDED: Self = Self(181);
    pub const QUEUED: Self = Self(182);
    pub const SESSION_PROGRESS: Self = Self(183);
    pub const EARLY_SESSION: Self = Self(199);
    pub const OK: Self = Self(200);
    pub const ACCEPTED: Self = Self(202);
    pub const MULTIPLE_CHOICES: Self = Self(300);
    pub const MOVED_PERMANENTLY: Self = Self(301);
    pub const MOVED_TEMPORARILY: Self = Self(302);
    pub const USE_PROXY: Self = Self(305);
    pub const ALTERNATIVE_SERVICE: Self = Self(380);
    pub const BAD_REQUEST: Self = Self(400);
    pub const UNAUTHORIZED: Self = Self(401);
    pub const PAYMENT_REQUIRED: Self = Self(402);
    pub const FORBIDDEN: Self = Self(403);
    pub const NOT_FOUND: Self = Self(404);
    pub const METHOD_NOT_ALLOWED: Self = Self(405);
    pub const NOT_ACCEPTABLE: Self = Self(406);
    pub const PROXY_AUTHENTICATION_REQUIRED: Self = Self(407);
    pub const REQUEST_TIMEOUT: Self = Self(408);
    pub const GONE: Self = Self(410);
    pub const REQUEST_ENTITY_TOO_LARGE: Self = Self(413);
    pub const REQUEST_URI_TOO_LONG: Self = Self(414);
    pub const UNSUPPORTED_MEDIA_TYPE: Self = Self(415);
    pub const UNSUPPORTED_URI_SCHEME: Self = Self(416);
    pub const CONDITION_REQUIRED: Self = Self(417);
    pub const BAD_EXTENSION: Self = Self(420);
    pub const EXTENSION_REQUIRED: Self = Self(421);
    pub const INTERVAL_TOO_BRIEF: Self = Self(423);
    pub const TEMPORARILY_UNAVAILABLE: Self = Self(480);
    pub const CALL_OR_TRANSACTION_DOES_NOT_EXIST: Self = Self(481);
    pub const LOOP_DETECTED: Self = Self(482);
    pub const TOO_MANY_HOPS: Self = Self(483);
    pub const ADDRESS_INCOMPLETE: Self = Self(484);
    pub const AMBIGUOUS: Self = Self(485);
    pub const BUSY_HERE: Self = Self(486);
    pub const REQUEST_TERMINATED: Self = Self(487);
    pub const NOT_ACCEPTABLE_HERE: Self = Self(488);
    pub const BAD_EVENT: Self = Self(489);
    pub const REQUEST_PENDING: Self = Self(491);
    pub const UNDECIPHERABLE: Self = Self(493);
    pub const SERVER_INTERNAL_ERROR: Self = Self(500);
    pub const NOT_IMPLEMENTED: Self = Self(501);
    pub const BAD_GATEWAY: Self = Self(502);
    pub const SERVICE_UNAVAILABLE: Self = Self(503);
    pub const SERVER_TIMEOUT: Self = Self(504);
    pub const VERSION_NOT_SUPPORTED: Self = Self(505);
    pub const MESSAGE_TOO_LARGE: Self = Self(513);
    pub const BUSY_EVERYWHERE: Self = Self(600);
    pub const DECLINE: Self = Self(603);
    pub const DOES_NOT_EXIST_ANYWHERE: Self = Self(604);
    pub const SESSION_NOT_ACCEPTABLE: Self = Self(606);

    pub const fn from_code(code: u16) -> Self {
        Self(code)
    }

    pub const fn code(&self) -> u16 {
        self.0
    }

    /// 理由短语。接收方应当忽略它，它只给人看；没有登记短语的码给出按类别的通用词
    /// （RFC 3261 的语法允许空短语，但不少设备见到空短语会判为畸形报文）。
    pub fn reason(&self) -> &'static str {
        match self.0 {
            100 => "Trying",
            180 => "Ringing",
            181 => "Call Is Being Forwarded",
            182 => "Queued",
            183 => "Session Progress",
            199 => "Early Session",
            200 => "OK",
            202 => "Accepted",
            300 => "Multiple Choices",
            301 => "Moved Permanently",
            302 => "Moved Temporarily",
            305 => "Use Proxy",
            380 => "Alternative Service",
            400 => "Bad Request",
            401 => "Unauthorized",
            402 => "Payment Required",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            406 => "Not Acceptable",
            407 => "Proxy Authentication Required",
            408 => "Request Timeout",
            410 => "Gone",
            413 => "Request Entity Too Large",
            414 => "Request-URI Too Long",
            415 => "Unsupported Media Type",
            416 => "Unsupported URI Scheme",
            417 => "Condition Required",
            420 => "Bad Extension",
            421 => "Extension Required",
            423 => "Interval Too Brief",
            480 => "Temporarily Unavailable",
            481 => "Call/Transaction Does Not Exist",
            482 => "Loop Detected",
            483 => "Too Many Hops",
            484 => "Address Incomplete",
            485 => "Ambiguous",
            486 => "Busy Here",
            487 => "Request Terminated",
            488 => "Not Acceptable Here",
            489 => "Bad Event",
            491 => "Request Pending",
            493 => "Undecipherable",
            500 => "Server Internal Error",
            501 => "Not Implemented",
            502 => "Bad Gateway",
            503 => "Service Unavailable",
            504 => "Server Timeout",
            505 => "Version Not Supported",
            513 => "Message Too Large",
            600 => "Busy Everywhere",
            603 => "Decline",
            604 => "Does Not Exist Anywhere",
            606 => "Session Not Acceptable",
            // 其余未登记的码：按类别的通用词。区间都避开了上面登记过的码。
            101..=179 | 184..=198 => "Provisional",
            201 | 203..=299 => "Success",
            303..=304 | 306..=379 | 381..=399 => "Redirection",
            409 | 411..=412 | 418..=419 | 422 | 424..=479 | 490 | 492 | 494..=499 => {
                "Request Error"
            }
            506..=512 | 514..=599 => "Server Error",
            601..=602 | 605 | 607..=699 => "Global Failure",
            _ => "Unknown",
        }
    }

    pub fn class(&self) -> ResponseClass {
        ResponseClass::from_code(self.code())
    }

    pub fn is_provisional(&self) -> bool {
        matches!(self.0, 100..=199)
    }

    pub fn is_success(&self) -> bool {
        matches!(self.0, 200..=299)
    }

    pub fn is_final(&self) -> bool {
        self.class().is_final()
    }

    pub fn is_error(&self) -> bool {
        self.class().is_error()
    }

    pub fn requires_reliable(&self) -> bool {
        self.is_provisional() && self.code() != 100
    }
}

impl fmt::Display for StatusCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.code(), self.reason())
    }
}

impl Default for StatusCode {
    fn default() -> Self {
        Self::BAD_REQUEST
    }
}

pub fn status_line(code: u16) -> String {
    let status = StatusCode::from_code(code);
    format!("SIP/2.0 {} {}\r\n", status.code(), status.reason())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 设备拒绝点播常用的 480 和平台对迟到 CANCEL 回的 481 都要原样保留：
    /// 认识不了的码会落到 400，排查时就会把「设备暂时不可用」看成「请求格式错」。
    #[test]
    fn a_known_final_response_keeps_its_code_and_reason() {
        for (code, status, reason) in [
            (
                480_u16,
                StatusCode::TEMPORARILY_UNAVAILABLE,
                "Temporarily Unavailable",
            ),
            (
                481,
                StatusCode::CALL_OR_TRANSACTION_DOES_NOT_EXIST,
                "Call/Transaction Does Not Exist",
            ),
        ] {
            assert_eq!(StatusCode::from_code(code), status);
            assert_eq!(status.code(), code);
            assert_eq!(status.reason(), reason);
            assert!(status.is_final() && status.is_error());
        }
    }

    /// 不认识的状态码必须原样保留（RFC 3261 §7.2：接收方接受任何状态码，只按类别解释）。
    ///
    /// 此前一律回退成 400：设备回 423 / 494 这类码时，平台记下的是「Bad Request」，
    /// 日志与上层判断都把「鉴权协商失败」读成「请求格式错」；平台自己生成未登记的码
    /// 时，线路上发出去的也是 400。按类别的判断同样要对未知码成立（184 是临时应答）。
    #[test]
    fn an_unknown_code_keeps_its_code_and_class() {
        for code in [184_u16, 299, 413, 415, 420, 423, 494, 701] {
            let status = StatusCode::from_code(code);
            assert_eq!(status.code(), code, "status code {code} was rewritten");
            let line = status_line(code);
            assert!(
                line.starts_with(&format!("SIP/2.0 {code} ")),
                "status line rewrote the code: {line:?}"
            );
            assert!(
                !status.reason().is_empty(),
                "reason phrase must not be empty"
            );
        }
        let early = StatusCode::from_code(184);
        assert_eq!(early.class(), ResponseClass::Provisional);
        assert!(early.is_provisional() && !early.is_final() && !early.is_error());
        // 2xx / 3xx 里的未登记码同样只按类别解释。
        let success = StatusCode::from_code(299);
        assert!(success.is_final() && !success.is_error() && success.is_success());
        let redirected = StatusCode::from_code(389);
        assert_eq!(redirected.class(), ResponseClass::Redirection);
        assert!(redirected.is_final() && !redirected.is_error() && !redirected.is_success());
        assert!(StatusCode::from_code(494).is_error());
        // 登记过的码仍是同一个值，可以与常量比较。
        assert_eq!(StatusCode::from_code(200), StatusCode::OK);
        assert_eq!(StatusCode::default(), StatusCode::BAD_REQUEST);
        // 未登记的码给出按类别的短语，而不是落到某一类里的具体原因。
        assert_eq!(StatusCode::from_code(184).reason(), "Provisional");
        assert_eq!(StatusCode::from_code(494).reason(), "Request Error");
        assert_eq!(StatusCode::from_code(701).reason(), "Unknown");
    }

    /// 登记过的码给各自的原因，其余 1xx–6xx 给按类别的通用词，范围之外是 `Unknown`；
    /// 通用词的区间不能盖住任何登记过的码。
    #[test]
    fn every_registered_code_keeps_its_own_reason() {
        const KNOWN: &[(u16, &str)] = &[
            (100, "Trying"),
            (180, "Ringing"),
            (181, "Call Is Being Forwarded"),
            (182, "Queued"),
            (183, "Session Progress"),
            (199, "Early Session"),
            (200, "OK"),
            (202, "Accepted"),
            (300, "Multiple Choices"),
            (301, "Moved Permanently"),
            (302, "Moved Temporarily"),
            (305, "Use Proxy"),
            (380, "Alternative Service"),
            (400, "Bad Request"),
            (401, "Unauthorized"),
            (402, "Payment Required"),
            (403, "Forbidden"),
            (404, "Not Found"),
            (405, "Method Not Allowed"),
            (406, "Not Acceptable"),
            (407, "Proxy Authentication Required"),
            (408, "Request Timeout"),
            (410, "Gone"),
            (413, "Request Entity Too Large"),
            (414, "Request-URI Too Long"),
            (415, "Unsupported Media Type"),
            (416, "Unsupported URI Scheme"),
            (417, "Condition Required"),
            (420, "Bad Extension"),
            (421, "Extension Required"),
            (423, "Interval Too Brief"),
            (480, "Temporarily Unavailable"),
            (481, "Call/Transaction Does Not Exist"),
            (482, "Loop Detected"),
            (483, "Too Many Hops"),
            (484, "Address Incomplete"),
            (485, "Ambiguous"),
            (486, "Busy Here"),
            (487, "Request Terminated"),
            (488, "Not Acceptable Here"),
            (489, "Bad Event"),
            (491, "Request Pending"),
            (493, "Undecipherable"),
            (500, "Server Internal Error"),
            (501, "Not Implemented"),
            (502, "Bad Gateway"),
            (503, "Service Unavailable"),
            (504, "Server Timeout"),
            (505, "Version Not Supported"),
            (513, "Message Too Large"),
            (600, "Busy Everywhere"),
            (603, "Decline"),
            (604, "Does Not Exist Anywhere"),
            (606, "Session Not Acceptable"),
        ];
        for (code, reason) in KNOWN {
            assert_eq!(StatusCode(*code).reason(), *reason, "code {code}");
        }
        for code in 0_u16..=999 {
            let status = StatusCode(code);
            if KNOWN.iter().any(|(known, _)| *known == code) {
                continue;
            }
            let expected = match code {
                100..=199 => "Provisional",
                200..=299 => "Success",
                300..=399 => "Redirection",
                400..=499 => "Request Error",
                500..=599 => "Server Error",
                600..=699 => "Global Failure",
                _ => "Unknown",
            };
            assert_eq!(status.reason(), expected, "code {code}");
        }
    }

    /// 解析出的应答保留线路上看到的码；平台登记过理由短语的码照旧给出短语。
    #[test]
    fn a_parsed_response_keeps_the_wire_code() {
        let parsed = crate::sip::core::parser::Parser::parse_response(
            "SIP/2.0 494 Security Agreement Required\r\nVia: SIP/2.0/UDP 1.1.1.1:5060;branch=z9hG4bK1\r\n\
             From: <sip:a@b>;tag=1\r\nTo: <sip:c@d>;tag=2\r\nCall-ID: 1\r\nCSeq: 1 INVITE\r\n\r\n",
        )
        .unwrap();
        assert_eq!(parsed.status_code(), 494);
        assert_eq!(parsed.reason, "Security Agreement Required");
        assert!(parsed.is_error());
        assert_eq!(
            StatusCode::from_code(415).reason(),
            "Unsupported Media Type"
        );
        assert_eq!(StatusCode::from_code(200), StatusCode::from_code(200));
        assert_ne!(StatusCode::from_code(200), StatusCode::from_code(494));
    }
}
