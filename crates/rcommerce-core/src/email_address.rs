//! Shared email address validation: RFC 5322 single-address parse via
//! lettre, rejecting commas, display-name tricks, and empty input. Used at
//! checkout, order creation, and the notification send channel.

use lettre::Address;

/// True when `email` parses as exactly one RFC 5322 mailbox address.
pub fn is_valid_email(email: &str) -> bool {
    let email = email.trim();
    if email.is_empty() {
        return false;
    }
    email.parse::<Address>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_addresses() {
        assert!(is_valid_email("jane@example.com"));
        assert!(is_valid_email("jane+tag@sub.example.co.uk"));
    }

    #[test]
    fn rejects_injection_and_garbage() {
        assert!(!is_valid_email(""));
        assert!(!is_valid_email("not-an-email"));
        assert!(!is_valid_email("a@x.com, b@y.com"));
        assert!(!is_valid_email("<img src=x>@x"));
        assert!(!is_valid_email("evil<script>alert(1)</script>@x.com"));
        assert!(!is_valid_email("a@x.com\r\nb@y.com"));
        assert!(!is_valid_email("a@x.com\nb@y.com"));
        assert!(!is_valid_email("Jake <jake@x.com>, moe@y.com"));
    }
}
