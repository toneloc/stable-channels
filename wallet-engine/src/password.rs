//! The app password. Only its hash is kept.

use ring::pbkdf2;
use ring::rand::{generate, SystemRandom};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::num::NonZeroU32;

/// What OWASP recommends for PBKDF2 with SHA-256.
const ROUNDS: u32 = 600_000;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Password {
    salt: String,
    hash: String,
    rounds: NonZeroU32,
}

impl Password {
    /// Takes a part of a second on purpose, so not for the screen's thread.
    pub fn new(text: &str) -> Self {
        Self::with_rounds(text, ROUNDS)
    }

    /// Few rounds are only good for tests.
    pub fn with_rounds(text: &str, rounds: u32) -> Self {
        let salt: [u8; 16] = generate(&SystemRandom::new())
            .expect("the system gives out random numbers")
            .expose();
        let rounds = NonZeroU32::new(rounds).unwrap_or(NonZeroU32::MIN);
        let mut hash = [0; 32];
        pbkdf2::derive(
            pbkdf2::PBKDF2_HMAC_SHA256,
            rounds,
            &salt,
            text.as_bytes(),
            &mut hash,
        );
        Self {
            salt: hex::encode(salt),
            hash: hex::encode(hash),
            rounds,
        }
    }

    /// As slow as making it.
    pub fn matches(&self, text: &str) -> bool {
        let (Ok(salt), Ok(hash)) = (hex::decode(&self.salt), hex::decode(&self.hash)) else {
            return false;
        };
        !hash.is_empty()
            && pbkdf2::verify(
                pbkdf2::PBKDF2_HMAC_SHA256,
                self.rounds,
                &salt,
                text.as_bytes(),
                &hash,
            )
            .is_ok()
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str("Password")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_same_password_matches() {
        let password = Password::with_rounds("Grüße 12 🔑", 10);
        assert!(password.matches("Grüße 12 🔑"));
        for wrong in [
            "",
            "grüße 12 🔑",
            "Grüße 12 🔑 ",
            " Grüße 12 🔑",
            "Grüße 12",
        ] {
            assert!(!password.matches(wrong), "{wrong:?}");
        }
    }

    #[test]
    fn the_password_itself_is_never_saved_or_printed() {
        let (one, two) = (
            Password::with_rounds("hunter22", 10),
            Password::with_rounds("hunter22", 10),
        );
        assert_ne!(one, two, "each has a salt of its own");
        let saved = serde_json::to_string(&one).unwrap();
        assert!(!saved.contains("hunter22"));
        let read: Password = serde_json::from_str(&saved).unwrap();
        assert!(read.matches("hunter22") && !read.matches("hunter23"));
        let printed = format!("{one:?}");
        assert!(!printed.contains(&one.hash) && !printed.contains("hunter22"));
    }

    #[test]
    fn damaged_records_match_nothing() {
        let good = Password::with_rounds("hunter22", 10);
        for damaged in [
            Password {
                hash: String::new(),
                ..good.clone()
            },
            Password {
                hash: "xyz".to_string(),
                ..good.clone()
            },
            Password {
                salt: "xyz".to_string(),
                ..good.clone()
            },
        ] {
            assert!(!damaged.matches("hunter22") && !damaged.matches(""));
        }
    }

    #[test]
    fn a_new_password_is_slow_to_guess() {
        assert_eq!(Password::new("hunter22").rounds.get(), 600_000);
    }
}
