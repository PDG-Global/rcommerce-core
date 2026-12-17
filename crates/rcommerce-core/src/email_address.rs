// Copyright (C) 2026 PDG Global Limited (Hong Kong)
// SPDX-License-Identifier: AGPL-3.0-or-later
//
// This file is part of rCommerce.
//
// rCommerce is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published
// by the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// rCommerce is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with rCommerce.  If not, see <https://www.gnu.org/licenses/>.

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
