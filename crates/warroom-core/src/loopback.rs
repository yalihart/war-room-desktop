//! Strict check for test-only overrides that may point at this machine and nowhere else.

/// True only for a plain `ws://` URL to this machine: host exactly `127.0.0.1`, `localhost` or `[::1]`,
/// an optional numeric port, then nothing or a path that starts with `/`.
///
/// Anything else is rejected, including userinfo (`ws://localhost:80@evil.com/`, where the text before
/// the `@` is a user name and the real host is `evil.com`), look-alike hosts (`ws://localhost.evil.com`),
/// a loopback name in the path, other schemes, whitespace and control characters.
pub fn loopback_ws_url(url: &str) -> bool {
    if url.bytes().any(|b| b <= b' ' || b == 0x7f || b == b'\\') {
        return false;
    }
    ["ws://127.0.0.1", "ws://localhost", "ws://[::1]"].iter().any(|prefix| {
        let Some(rest) = url.strip_prefix(prefix) else { return false };
        let after_port = match rest.strip_prefix(':') {
            Some(r) => {
                let digits = r.bytes().take_while(u8::is_ascii_digit).count();
                if digits == 0 || digits > 5 {
                    return false;
                }
                &r[digits..]
            }
            None => rest,
        };
        after_port.is_empty() || after_port.starts_with('/')
    })
}

/// True only for a TLS `wss://` URL pointing strictly at the official Israeli relay host
/// (`alerts.yalihart.com`), with no userinfo, whitespace, or look-alike host suffix.
pub fn allowed_relay_ws_url(url: &str) -> bool {
    if url.bytes().any(|b| b <= b' ' || b == 0x7f || b == b'\\') {
        return false;
    }
    let Some(rest) = url.strip_prefix("wss://alerts.yalihart.com") else {
        return false;
    };
    rest.is_empty() || rest.starts_with('/')
}

#[cfg(test)]
mod tests {
    #[test]
    fn relay_ws_url_allows_only_official_host() {
        assert!(allowed_relay_ws_url(crate::RELAY_WS_URL));
        assert!(allowed_relay_ws_url("wss://alerts.yalihart.com"));
        assert!(allowed_relay_ws_url("wss://alerts.yalihart.com/socket"));
        for bad in [
            "ws://alerts.yalihart.com/socket",
            "wss://alerts.yalihart.com.evil.com/socket",
            "wss://alerts.yalihart.com@evil.com/socket",
            "wss://evil.com/alerts.yalihart.com",
            "wss://alerts.yalihart.com:443@evil.com/",
            "wss://alerts.yalihart.com\n",
            "",
        ] {
            assert!(!allowed_relay_ws_url(bad), "{bad:?}");
        }
    }

    use super::*;

    #[test]
    fn real_loopback_ws_urls_pass() {
        for ok in [
            "ws://localhost:8080",
            "ws://127.0.0.1:8080/path",
            "ws://[::1]:8080",
            "ws://localhost",
            "ws://127.0.0.1/",
            "ws://[::1]",
            "ws://localhost:9100/x?y=1",
        ] {
            assert!(loopback_ws_url(ok), "{ok}");
        }
    }

    #[test]
    fn host_spoofing_and_other_schemes_are_rejected() {
        for bad in [
            "ws://localhost:80@evil.com/",
            "ws://127.0.0.1@evil.com/",
            "ws://localhost:@evil.com/",
            "ws://[::1]:80@evil.com/",
            "ws://evil.com@localhost/",
            "ws://evil.com/localhost",
            "ws://localhost.evil.com",
            "ws://localhost.evil.com/",
            "ws://127.0.0.1.evil.com/",
            "ws://localhostevil.com/",
            "ws://localhost#@evil.com/",
            "ws://localhost?@evil.com/",
            "ws://localhost\\@evil.com/",
            "ws://localhost /evil.com",
            " ws://localhost:8080",
            "ws://localhost:8080\n",
            "ws://LOCALHOST:8080",
            "ws://localhost:abc/",
            "ws://localhost:/",
            "ws://localhost:123456/",
            "ws://[::1]evil.com/",
            "wss://127.0.0.1/x",
            "http://localhost:8080",
            "ws://example.com/",
            "",
        ] {
            assert!(!loopback_ws_url(bad), "{bad:?}");
        }
    }
}
