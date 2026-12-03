# Changelog

## 0.1.1

- Dependencies: sha2 0.11, hmac 0.13, getrandom 0.4, base64 0.23. The crate now needs Rust 1.88, as they do.
- Post-quantum review: the crate holds no public-key cryptography. CSP nonces come from the operating system's random source, and the PBKDF2-HMAC-SHA256 password hashes and SHA-256 lockout keys stay safe against quantum computers at these sizes. Post-quantum protection for traffic is the TLS layer's job (see the README).

## 0.1.0

- First release: the `Phalanx` layer (security headers, CSRF, sign-in required by default, forced password change, CSP nonces and violation reports), `Lockout`, `KnownPasswords`, `Refusals`, `MediaPolicy`, `safe_next`, `scope` and `Revocations`.
