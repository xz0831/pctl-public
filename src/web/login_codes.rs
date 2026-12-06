//! One-use login-code hashes, kept only by the live listener.
use anyhow::{Result, ensure};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
const AGE: Duration = Duration::from_secs(60);
const LIMIT: usize = 128;
#[derive(Default)]
pub struct Codes {
    issued: HashMap<String, Instant>,
}
impl Codes {
    fn expire(&mut self, now: Instant) {
        self.issued
            .retain(|_, at| now.saturating_duration_since(*at) < AGE);
    }
    pub fn issue_hash(&mut self, hash: String, now: Instant) -> Result<()> {
        self.expire(now);
        ensure!(
            self.issued.len() < LIMIT,
            "too many login codes; try again in 60 seconds"
        );
        self.issued.insert(hash, now);
        Ok(())
    }
    pub fn take_hash(&mut self, hash: &str, now: Instant) -> bool {
        self.expire(now);
        self.issued.remove(hash).is_some()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codes_are_one_use_expire_at_sixty_seconds_and_stay_bounded() {
        let mut codes = Codes::default();
        let start = Instant::now();
        codes.issue_hash("one".into(), start).unwrap();
        assert!(codes.take_hash("one", start + Duration::from_secs(59)));
        assert!(!codes.take_hash("one", start + Duration::from_secs(59)));
        codes.issue_hash("expired".into(), start).unwrap();
        assert!(!codes.take_hash("expired", start + AGE));
        assert!(codes.issued.is_empty());
        for i in 0..LIMIT {
            codes.issue_hash(i.to_string(), start).unwrap();
        }
        assert!(codes.issue_hash("extra".into(), start).is_err());
        codes
            .issue_hash("after expiry".into(), start + AGE)
            .unwrap();
        assert_eq!(codes.issued.len(), 1);
    }
}
