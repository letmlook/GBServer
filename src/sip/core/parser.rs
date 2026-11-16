use super::message::{canonical_header_name, SipMessage, SipRequest, SipResponse};
use super::method::SipMethod;
use super::status::StatusCode;
use anyhow::{anyhow, Result};
use quick_xml::{events::Event, Reader};
use std::collections::HashMap;

pub struct Parser;

impl Parser {
    pub fn parse(raw: &[u8]) -> Result<SipMessage> {
        let (text, transcoded) = Self::decode_xml_message(raw)?;
        let text = text.trim();
        let mut message = if text.starts_with("SIP/") {
            SipMessage::Response(Self::parse_response(text)?)
        } else {
            SipMessage::Request(Self::parse_request(text)?)
        };
        if transcoded {
            let headers = match &mut message {
                SipMessage::Request(req) => &mut req.headers,
                SipMessage::Response(resp) => {
                    for (name, value) in &mut resp.ordered_headers {
                        if name == "content-type" || name == "c" {
                            *value = Self::utf8_content_type(value);
                        }
                    }
                    &mut resp.headers
                }
            };
            for name in ["content-type", "c"] {
                if let Some(value) = headers.get_mut(name) {
                    *value = Self::utf8_content_type(value);
                }
            }
        }
        Ok(message)
    }

    fn content_type_parts(value: &str) -> Vec<&str> {
        let mut pieces = Vec::new();
        let (mut start, mut quoted, mut escaped) = (0, false, false);
        for (index, ch) in value.char_indices() {
            if escaped {
                escaped = false;
                continue;
            }
            if quoted && ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == '"' {
                quoted = !quoted;
            }
            if ch == ';' && !quoted {
                pieces.push(&value[start..index]);
                start = index + 1;
            }
        }
        pieces.push(&value[start..]);
        pieces
    }

    fn utf8_content_type(value: &str) -> String {
        Self::content_type_parts(value)
            .into_iter()
            .enumerate()
            .map(|(index, part)| match part.split_once('=') {
                Some((name, _)) if index > 0 && name.trim().eq_ignore_ascii_case("charset") => {
                    " charset=UTF-8".to_owned()
                }
                _ => part.to_owned(),
            })
            .collect::<Vec<_>>()
            .join(";")
    }

    fn append_header_line(headers: &mut Vec<(String, String)>, line: &str) {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some((_, value)) = headers.last_mut() {
                if !value.is_empty() {
                    value.push(' ');
                }
                value.push_str(line.trim());
            }
        } else if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }

    fn header_map(ordered: &[(String, String)]) -> HashMap<String, String> {
        let mut headers = HashMap::new();
        for (name, value) in ordered {
            let name = canonical_header_name(name).to_string();
            // The first Via is the topmost hop; preserve existing last-value
            // semantics for other repeated headers.
            if name == "via" {
                headers.entry(name).or_insert_with(|| value.clone());
            } else {
                headers.insert(name, value.clone());
            }
        }
        headers
    }

    fn decode_xml_message(raw: &[u8]) -> Result<(std::borrow::Cow<'_, str>, bool)> {
        let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            return Ok((String::from_utf8_lossy(raw), false));
        };
        let body = &raw[split + 4..];
        if body.starts_with(&[0xef, 0xbb, 0xbf]) {
            return Ok((String::from_utf8_lossy(raw), false));
        }
        let header = String::from_utf8_lossy(&raw[..split]);
        let mut ordered = Vec::new();
        for line in header.split("\r\n").skip(1) {
            Self::append_header_line(&mut ordered, line);
        }
        let content_type = ordered
            .iter()
            .rev()
            .find(|(name, _)| canonical_header_name(name) == "content-type")
            .map(|(_, value)| value.as_str());
        let header_label = content_type.and_then(|value| {
            let parts = Self::content_type_parts(value);
            let media = parts.first()?.trim().to_ascii_lowercase();
            if media != "application/xml" && media != "text/xml" && !media.ends_with("+xml") {
                return None;
            }
            parts
                .into_iter()
                .skip(1)
                .filter_map(|part| part.split_once('='))
                .find(|(name, _)| name.trim().eq_ignore_ascii_case("charset"))
                .map(|(_, value)| value.trim().trim_matches('"').as_bytes().to_vec())
        });
        let mut reader = Reader::from_reader(body);
        let mut buf = Vec::new();
        let declaration_label = match reader.read_event_into(&mut buf) {
            Ok(Event::Decl(decl)) => match decl.encoding() {
                Some(Ok(label)) => Some(label.into_owned()),
                _ => None,
            },
            _ => None,
        };
        let Some(label) = header_label.or_else(|| declaration_label.clone()) else {
            return Ok((String::from_utf8_lossy(raw), false));
        };
        let encoding = if label.eq_ignore_ascii_case(b"gb2312")
            || label.eq_ignore_ascii_case(b"gbk")
            || label.eq_ignore_ascii_case(b"gb_2312-80")
        {
            encoding_rs::GBK
        } else if label.eq_ignore_ascii_case(b"gb18030") {
            encoding_rs::GB18030
        } else {
            return Ok((String::from_utf8_lossy(raw), false));
        };
        let decoded = encoding
            .decode_without_bom_handling_and_without_replacement(body)
            .ok_or_else(|| anyhow!("invalid declared XML encoding"))?;
        let mut decoded = decoded.into_owned();
        if let Some(end) = decoded.find("?>") {
            let declaration = &decoded[..end];
            if let Some(decl_label) = declaration_label {
                if let Some(pos) = declaration.rfind(std::str::from_utf8(&decl_label)?) {
                    decoded.replace_range(pos..pos + decl_label.len(), "UTF-8");
                }
            }
        }
        let mut text = String::from_utf8_lossy(&raw[..split + 4]).into_owned();
        text.push_str(&decoded);
        Ok((std::borrow::Cow::Owned(text), true))
    }

    pub fn parse_request(text: &str) -> Result<SipRequest> {
        let mut lines = text.split("\r\n");
        let request_line = lines.next().unwrap_or("");

        let parts: Vec<&str> = request_line.split_whitespace().collect();
        if parts.len() < 3 {
            return Err(anyhow!("Invalid request line: {}", request_line));
        }

        let method = SipMethod::from_str(parts[0]);
        let uri = parts[1].to_string();
        let version = parts[2].to_string();

        if version != "SIP/2.0" {
            return Err(anyhow!("Unsupported SIP version: {}", version));
        }

        let mut ordered_headers = Vec::new();
        let mut body = None;
        let mut in_body = false;
        let mut body_content = String::new();

        for line in lines {
            if line.is_empty() {
                in_body = true;
                continue;
            }
            if in_body {
                if !body_content.is_empty() {
                    body_content.push_str("\r\n");
                }
                body_content.push_str(line);
                continue;
            }
            Self::append_header_line(&mut ordered_headers, line);
        }

        if !body_content.is_empty() {
            body = Some(body_content);
        }

        Ok(SipRequest {
            method,
            uri,
            version,
            headers: Self::header_map(&ordered_headers),
            ordered_headers,
            body,
        })
    }

    pub fn parse_response(text: &str) -> Result<SipResponse> {
        let mut lines = text.split("\r\n");
        let status_line = lines.next().unwrap_or("");

        let parts: Vec<&str> = status_line.split_whitespace().collect();
        if parts.len() < 3 {
            return Err(anyhow!("Invalid status line: {}", status_line));
        }

        let version = parts[0].to_string();
        if version != "SIP/2.0" {
            return Err(anyhow!("Unsupported SIP version: {}", version));
        }

        let status_code: u16 = parts[1]
            .parse()
            .map_err(|_| anyhow!("Invalid status code: {}", parts[1]))?;
        let reason = parts[2..].join(" ");

        let mut ordered_headers: Vec<(String, String)> = Vec::new();
        let mut body = None;
        let mut in_body = false;
        let mut body_content = String::new();

        for line in lines {
            if line.is_empty() {
                in_body = true;
                continue;
            }
            if in_body {
                if !body_content.is_empty() {
                    body_content.push_str("\r\n");
                }
                body_content.push_str(line);
                continue;
            }
            Self::append_header_line(&mut ordered_headers, line);
        }

        if !body_content.is_empty() {
            body = Some(body_content);
        }

        let status = StatusCode::from_code(status_code);
        Ok(SipResponse {
            version,
            status_code: status,
            reason,
            headers: Self::header_map(&ordered_headers),
            ordered_headers,
            body,
        })
    }

    pub fn generate_response(
        status_code: u16,
        reason: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> String {
        let mut response = format!("SIP/2.0 {} {}\r\n", status_code, reason);
        for (name, value) in headers {
            // Content-Length 一律由这里统一生成：调用方再传一个会产生
            // **重复的 Content-Length 头**，接收方对"以哪个为准"可以有不同
            // 解释（RFC 7230 §3.3.2 把重复且不一致的长度视为潜在攻击）。
            if name.eq_ignore_ascii_case("content-length") {
                continue;
            }
            response.push_str(&format!("{}: {}\r\n", name, value));
        }
        if let Some(b) = body {
            response.push_str(&format!("Content-Length: {}\r\n\r\n{}", b.len(), b));
        } else {
            response.push_str("Content-Length: 0\r\n\r\n");
        }
        response
    }

    pub fn generate_response_from_status(
        status: StatusCode,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> String {
        Self::generate_response(status.code(), status.reason(), headers, body)
    }

    pub fn generate_request(
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> String {
        let mut request = format!("{} {} SIP/2.0\r\n", method, uri);
        for (name, value) in headers {
            // 同 generate_response：长度由这里统一生成，避免重复头
            if name.eq_ignore_ascii_case("content-length") {
                continue;
            }
            request.push_str(&format!("{}: {}\r\n", name, value));
        }
        if let Some(b) = body {
            request.push_str(&format!("Content-Length: {}\r\n\r\n{}", b.len(), b));
        } else {
            request.push_str("Content-Length: 0\r\n\r\n");
        }
        request
    }

    pub fn generate_request_from_method(
        method: SipMethod,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<&str>,
    ) -> String {
        Self::generate_request(method.as_str(), uri, headers, body)
    }

    pub fn generate_trying_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_response(
            100,
            "Trying",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_ringing_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
        contact: &str,
    ) -> String {
        Self::generate_response(
            180,
            "Ringing",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Contact", contact),
            ],
            None,
        )
    }

    pub fn generate_session_progress_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
        contact: &str,
        body: Option<&str>,
    ) -> String {
        Self::generate_response(
            183,
            "Session Progress",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Contact", contact),
            ],
            body,
        )
    }

    pub fn generate_bad_request_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_response(
            400,
            "Bad Request",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_not_found_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_response(
            404,
            "Not Found",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_method_not_allowed_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_response(405, "Method Not Allowed", &[
            ("Via", via),
            ("From", from),
            ("To", to),
            ("Call-ID", call_id),
            ("CSeq", cseq),
            ("Allow", "INVITE, ACK, CANCEL, BYE, REGISTER, OPTIONS, MESSAGE, INFO, SUBSCRIBE, NOTIFY, REFER, PRACK, UPDATE"),
        ], None)
    }

    pub fn generate_request_timeout_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_response(
            408,
            "Request Timeout",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_busy_here_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_response(
            486,
            "Busy Here",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_request_terminated_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_response(
            487,
            "Request Terminated",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_not_acceptable_here_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_response(
            488,
            "Not Acceptable Here",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_server_internal_error_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_response(
            500,
            "Server Internal Error",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_not_implemented_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_response(
            501,
            "Not Implemented",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_service_unavailable_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_response(
            503,
            "Service Unavailable",
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_ok_response(
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
        contact: Option<&str>,
        body: Option<&str>,
    ) -> String {
        let mut headers = vec![
            ("Via", via),
            ("From", from),
            ("To", to),
            ("Call-ID", call_id),
            ("CSeq", cseq),
        ];
        if let Some(c) = contact {
            headers.push(("Contact", c));
        }
        let h: Vec<(&str, &str)> = headers;
        Self::generate_response(200, "OK", &h, body)
    }

    pub fn generate_www_authenticate_response(
        realm: &str,
        nonce: &str,
        opaque: Option<&str>,
    ) -> String {
        let mut auth = format!("Digest realm=\"{}\", nonce=\"{}\"", realm, nonce);
        if let Some(o) = opaque {
            auth.push_str(&format!(", opaque=\"{}\"", o));
        }
        auth.push_str(", algorithm=MD5, qop=\"auth\"");
        auth
    }

    pub fn generate_proxy_authenticate_response(
        realm: &str,
        nonce: &str,
        opaque: Option<&str>,
    ) -> String {
        let mut auth = format!("Digest realm=\"{}\", nonce=\"{}\"", realm, nonce);
        if let Some(o) = opaque {
            auth.push_str(&format!(", opaque=\"{}\"", o));
        }
        auth.push_str(", algorithm=MD5, qop=\"auth\"");
        auth
    }

    pub fn generate_ack(
        uri: &str,
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_request(
            "ACK",
            uri,
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_cancel(
        uri: &str,
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_request(
            "CANCEL",
            uri,
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_prack(
        uri: &str,
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
        rack: &str,
    ) -> String {
        Self::generate_request(
            "PRACK",
            uri,
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("RAck", rack),
            ],
            None,
        )
    }

    pub fn generate_bye(
        uri: &str,
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
    ) -> String {
        Self::generate_request(
            "BYE",
            uri,
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            None,
        )
    }

    pub fn generate_subscribe(
        uri: &str,
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: u32,
        event: &str,
        expires: u32,
    ) -> String {
        Self::generate_request(
            "SUBSCRIBE",
            uri,
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", &format!("{} SUBSCRIBE", cseq)),
                ("Event", event),
                ("Expires", &expires.to_string()),
            ],
            None,
        )
    }

    pub fn generate_notify(
        uri: &str,
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: u32,
        event: &str,
        subscription_state: &str,
    ) -> String {
        Self::generate_request(
            "NOTIFY",
            uri,
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", &format!("{} NOTIFY", cseq)),
                ("Event", event),
                ("Subscription-State", subscription_state),
            ],
            None,
        )
    }

    pub fn generate_refer(
        uri: &str,
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
        refer_to: &str,
    ) -> String {
        Self::generate_request(
            "REFER",
            uri,
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
                ("Refer-To", refer_to),
            ],
            None,
        )
    }

    pub fn generate_update(
        uri: &str,
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
        body: Option<&str>,
    ) -> String {
        Self::generate_request(
            "UPDATE",
            uri,
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            body,
        )
    }

    pub fn generate_info(
        uri: &str,
        via: &str,
        from: &str,
        to: &str,
        call_id: &str,
        cseq: &str,
        body: Option<&str>,
    ) -> String {
        Self::generate_request(
            "INFO",
            uri,
            &[
                ("Via", via),
                ("From", from),
                ("To", to),
                ("Call-ID", call_id),
                ("CSeq", cseq),
            ],
            body,
        )
    }
}

#[cfg(test)]
mod recovery_header_tests {
    use super::Parser;

    #[test]
    fn folded_and_compact_headers_are_available_to_request_and_response_handlers() {
        let request = Parser::parse_request("REGISTER sip:s@example SIP/2.0\r\nv: SIP/2.0/TCP device:5060;\r\n branch=z9hG4bKfirst\r\nVia: SIP/2.0/TCP proxy:5060;branch=z9hG4bKsecond\r\nf: <sip:device@example>;\r\n tag=local\r\nt: <sip:device@example>\r\ni: registration\r\nm: <sip:device@host>\r\nl:\r\n 0\r\n\r\n").unwrap();
        assert_eq!(
            request.header("via").map(String::as_str),
            Some("SIP/2.0/TCP device:5060; branch=z9hG4bKfirst")
        );
        assert_eq!(
            request.header("from").map(String::as_str),
            Some("<sip:device@example>; tag=local")
        );
        assert_eq!(
            request.header("to").map(String::as_str),
            Some("<sip:device@example>")
        );
        assert_eq!(
            request.header("call-id").map(String::as_str),
            Some("registration")
        );
        assert_eq!(
            request.header("contact").map(String::as_str),
            Some("<sip:device@host>")
        );
        assert_eq!(
            request.header("content-length").map(String::as_str),
            Some("0")
        );

        let response = Parser::parse_response("SIP/2.0 200 OK\r\nv: SIP/2.0/TCP device:5060;\r\n branch=z9hG4bKfirst\r\ni: registration\r\nt: <sip:device@example>;\r\n tag=remote\r\nm: <sip:device@host>\r\nl: 0\r\n\r\n").unwrap();
        assert_eq!(
            response.header("via").map(String::as_str),
            Some("SIP/2.0/TCP device:5060; branch=z9hG4bKfirst")
        );
        assert_eq!(
            response.header("to").map(String::as_str),
            Some("<sip:device@example>; tag=remote")
        );
        assert_eq!(
            response.header("call-id").map(String::as_str),
            Some("registration")
        );
        assert_eq!(
            response.header("contact").map(String::as_str),
            Some("<sip:device@host>")
        );
        assert_eq!(
            response.header("content-length").map(String::as_str),
            Some("0")
        );
    }

    #[test]
    fn folded_content_type_selects_gbk_decoder() {
        let mut raw = b"MESSAGE sip:s@example SIP/2.0\r\nc: Application/MANSCDP+xml;\r\n charset=GBK\r\nContent-Length: 4\r\n\r\n".to_vec();
        raw.extend_from_slice(&[0xd6, 0xd0, 0xce, 0xc4]);
        let super::SipMessage::Request(request) = Parser::parse(&raw).unwrap() else {
            panic!("expected request");
        };
        assert_eq!(request.body.as_deref(), Some("中文"));
        assert!(request
            .header("content-type")
            .unwrap()
            .contains("charset=UTF-8"));
    }

    #[test]
    fn response_preserves_repeated_route_and_contact_headers_in_wire_order() {
        let response = Parser::parse_response("SIP/2.0 200 OK\r\nRecord-Route: <sip:first.example;lr>,\r\n <sip:folded.example;lr>\r\nrecord-route: \"edge, west\" <sip:second.example;lr>\r\nContact: <sip:first-contact@example.test>\r\ncontact: <sip:second-contact@example.test>\r\nContent-Length: 0\r\n\r\n").unwrap();
        let routes: Vec<_> = response
            .ordered_headers
            .iter()
            .filter(|(name, _)| name == "record-route")
            .map(|(_, value)| value.as_str())
            .collect();
        let contacts: Vec<_> = response
            .ordered_headers
            .iter()
            .filter(|(name, _)| name == "contact")
            .map(|(_, value)| value.as_str())
            .collect();
        assert_eq!(
            routes,
            [
                "<sip:first.example;lr>, <sip:folded.example;lr>",
                "\"edge, west\" <sip:second.example;lr>"
            ]
        );
        assert_eq!(
            contacts,
            [
                "<sip:first-contact@example.test>",
                "<sip:second-contact@example.test>"
            ]
        );
        assert_eq!(
            response.headers.get("record-route").unwrap(),
            "\"edge, west\" <sip:second.example;lr>"
        );
    }
}

#[cfg(test)]
mod charset_tests {
    use super::{Parser, SipMessage};

    #[test]
    fn gb2312_catalog_body_decodes_without_changing_wire_length() {
        let mut body = b"<?xml version=\"1.0\" encoding=\"GB2312\"?><Response><CmdType>Catalog</CmdType><Name>".to_vec();
        body.extend_from_slice(&[0xd6, 0xd0, 0xce, 0xc4]);
        body.extend_from_slice(b"</Name></Response>");
        let mut raw = format!("MESSAGE sip:server@example SIP/2.0\r\nContent-Type: Application/MANSCDP+xml; charset=GB2312; x=\"a;charset=other\"\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        raw.extend_from_slice(&body);
        let SipMessage::Request(req) = Parser::parse(&raw).unwrap() else {
            panic!("expected request")
        };
        assert!(req.body.as_ref().unwrap().contains("<Name>中文</Name>"));
        assert!(req.body.as_ref().unwrap().contains("encoding=\"UTF-8\""));
        assert_eq!(
            req.header("content-type").unwrap(),
            "Application/MANSCDP+xml; charset=UTF-8; x=\"a;charset=other\""
        );
        assert!(req.to_string().contains("charset=UTF-8"));
        assert_eq!(
            req.header("content-length").unwrap(),
            &body.len().to_string()
        );
    }

    #[test]
    fn malformed_declared_gbk_is_rejected_and_unlabelled_bytes_keep_legacy_behavior() {
        let mut malformed = b"MESSAGE sip:s@example SIP/2.0\r\nContent-Length: 0\r\n\r\n<?xml version=\"1.0\" encoding=\"GBK\"?><Name>".to_vec();
        malformed.push(0xff);
        malformed.extend_from_slice(b"</Name>");
        assert!(Parser::parse(&malformed).is_err());
        let legacy = b"MESSAGE sip:s@example SIP/2.0\r\n\r\n\xff";
        let SipMessage::Request(req) = Parser::parse(legacy).unwrap() else {
            panic!("expected request")
        };
        assert_eq!(req.body.as_deref(), Some("\u{fffd}"));
    }

    #[test]
    fn gb18030_response_and_utf8_request_are_decoded_correctly() {
        let xml =
            "<?xml version='1.0' encoding='gb18030'?><Response><Name>中文😀</Name></Response>";
        let (body, _, errors) = encoding_rs::GB18030.encode(xml);
        assert!(!errors);
        let mut wire =
            format!("SIP/2.0 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        wire.extend_from_slice(&body);
        let SipMessage::Response(response) = Parser::parse(&wire).unwrap() else {
            panic!("expected response")
        };
        let body = response.body.unwrap();
        assert!(body.contains("encoding='UTF-8'"));
        assert!(body.contains("<Name>中文😀</Name>"));
        let utf8 = "MESSAGE sip:s@example SIP/2.0\r\n\r\n<?xml version='1.0' encoding='UTF-8'?><Name>中文</Name>";
        let SipMessage::Request(request) = Parser::parse(utf8.as_bytes()).unwrap() else {
            panic!("expected request")
        };
        assert!(request.body.unwrap().contains("<Name>中文</Name>"));
    }

    #[test]
    fn xml_content_type_charset_without_declaration_and_conflicting_declaration() {
        let mut raw = b"MESSAGE sip:s@example SIP/2.0\r\nContent-Type: Application/MANSCDP+xml; charset=GBK\r\n\r\n<Name>".to_vec();
        raw.extend_from_slice(&[0xd6, 0xd0, 0xce, 0xc4]);
        raw.extend_from_slice(b"</Name>");
        let SipMessage::Request(req) = Parser::parse(&raw).unwrap() else {
            panic!("expected request")
        };
        assert_eq!(req.body.as_deref(), Some("<Name>中文</Name>"));
        assert_eq!(
            req.header("content-type").unwrap(),
            "Application/MANSCDP+xml; charset=UTF-8"
        );
        let conflict = "MESSAGE sip:s@example SIP/2.0\r\nContent-Type: Application/MANSCDP+xml; charset=UTF-8\r\n\r\n<?xml version='1.0' encoding='GBK'?><Name>中文</Name>";
        let SipMessage::Request(req) = Parser::parse(conflict.as_bytes()).unwrap() else {
            panic!("expected request")
        };
        assert!(req.body.unwrap().contains("<Name>中文</Name>"));
    }
}
