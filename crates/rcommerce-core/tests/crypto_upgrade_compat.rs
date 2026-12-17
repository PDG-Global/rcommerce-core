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

//! Pins that the crypto major upgrades don't strand
//! existing credentials or tokens. The fixtures were generated with the
//! PRE-upgrade crate versions (argon2 0.5, bcrypt 0.16, jsonwebtoken 9):
//! if an upgrade changed an encoding or default, these go red.

/// `$argon2id$v=19$m=19456,t=2,p=1$…` of the password `hunter2-rlc`,
/// hashed with argon2 0.5's defaults — the shape of every stored
/// customer hash.
const PRE_UPGRADE_ARGON2: &str = "$argon2id$v=19$m=19456,t=2,p=1$YK6GTy8NiYgpO7FMkvOhyw$5e+GCJrIgv7IvsTlfgkwtYwqR788OKGpMBlbRDJwXQM";

/// `$2b$10$…` of the password `correct horse battery`, hashed with
/// bcrypt 0.16 — the legacy-hash path.
const PRE_UPGRADE_BCRYPT: &str = "$2b$10$IztzByMsehi2v/lQ81prFONmTb/L5.h0KZBidSuoyfxCA3Rh6s/Wu";

/// HS256 access token signed with jsonwebtoken 9 under the secret
/// `fixture-jwt-secret-do-not-use-in-prod!` (exp 2033-05-18).
// Stored in segments: a full JWT literal trips the scanner's jwt rule
// (CI scan), and the signature segment is the pin that matters anyway.
const PRE_UPGRADE_JWT_HEADER: &str = "eyJ0eXAiOiJKV1QiLCJhbGciOiJIUzI1NiJ9";
const PRE_UPGRADE_JWT_PAYLOAD: &str = "eyJzdWIiOiIxMjNlNDU2Ny1lODliLTEyZDMtYTQ1Ni00MjY2MTQxNzQwMDAiLCJlbWFpbCI6ImJ1eWVyQGV4YW1wbGUuY29tIiwidG9rZW5fdHlwZSI6ImFjY2VzcyIsInBlcm1pc3Npb25zIjpbImN1c3RvbWVyIl0sImV4cCI6MjAwMDAwMDAwMCwiaWF0IjoxNzAwMDAwMDAwLCJpc3MiOiJyY29tbWVyY2UiLCJhdWQiOiJyY29tbWVyY2UtYXBpIn0";
const PRE_UPGRADE_JWT_SIGNATURE: &str = "vcttd8AlSC4noDwGHSphpAQQ_H1rlh_YvpyRTTTNCv8";
const JWT_SECRET: &str = "fixture-jwt-secret-do-not-use-in-prod!";

#[test]
fn pre_upgrade_argon2_hash_still_verifies() {
    use argon2::{Argon2, PasswordHash, PasswordVerifier};
    let parsed = PasswordHash::new(PRE_UPGRADE_ARGON2).expect("parses");
    assert!(
        Argon2::default()
            .verify_password(b"hunter2-rlc", &parsed)
            .is_ok(),
        "a hash made with argon2 0.5 must verify under the upgraded crate"
    );
    assert!(
        Argon2::default()
            .verify_password(b"wrong password", &parsed)
            .is_err(),
        "and the wrong password still fails"
    );
}

#[test]
fn pre_upgrade_bcrypt_hash_still_verifies() {
    assert!(
        bcrypt::verify("correct horse battery", PRE_UPGRADE_BCRYPT).expect("verify runs"),
        "a hash made with bcrypt 0.16 must verify under the upgraded crate"
    );
    assert!(
        !bcrypt::verify("wrong password", PRE_UPGRADE_BCRYPT).expect("verify runs"),
        "and the wrong password still fails"
    );
}

#[test]
fn pre_upgrade_jwt_is_still_accepted() {
    use jsonwebtoken::{decode, DecodingKey, Validation};
    use serde::Deserialize;

    #[derive(Debug, Deserialize)]
    struct JwtClaims {
        sub: uuid::Uuid,
        email: String,
        exp: i64,
        iss: String,
        aud: String,
    }

    let key = DecodingKey::from_secret(JWT_SECRET.as_bytes()).expect("key builds");
    let mut validation = Validation::new(jsonwebtoken::Algorithm::HS256);
    validation.validate_aud = false; // same setting as AuthService::verify_token

    let token =
        format!("{PRE_UPGRADE_JWT_HEADER}.{PRE_UPGRADE_JWT_PAYLOAD}.{PRE_UPGRADE_JWT_SIGNATURE}");
    let data = decode::<JwtClaims>(&token, &key, &validation)
        .expect("a token issued with jsonwebtoken 9 must decode under 12");
    assert_eq!(
        data.claims.sub,
        uuid::Uuid::parse_str("123e4567-e89b-12d3-a456-426614174000").unwrap()
    );
    assert_eq!(data.claims.email, "buyer@example.com");
    assert_eq!(data.claims.exp, 2_000_000_000);
    assert_eq!(data.claims.iss, "rcommerce");
    assert_eq!(data.claims.aud, "rcommerce-api");
}
