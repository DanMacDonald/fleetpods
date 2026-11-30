use super::time::MonoMs;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Evidence<T> {
    #[default]
    Unknown,
    Absent,
    Stale {
        value: T,
        at: MonoMs,
    },
    Fresh {
        value: T,
        at: MonoMs,
    },
}

impl<T> Evidence<T> {
    pub fn fresh(value: T, at: MonoMs) -> Self {
        Self::Fresh { value, at }
    }

    pub fn fresh_ref(&self) -> Option<&T> {
        match self {
            Self::Fresh { value, .. } => Some(value),
            _ => None,
        }
    }

    pub fn as_fresh(&self) -> Option<&T> {
        self.fresh_ref()
    }

    pub fn known(&self) -> Option<&T> {
        match self {
            Self::Fresh { value, .. } | Self::Stale { value, .. } => Some(value),
            _ => None,
        }
    }

    pub fn at(&self) -> Option<MonoMs> {
        match self {
            Self::Fresh { at, .. } | Self::Stale { at, .. } => Some(*at),
            _ => None,
        }
    }

    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }

    pub fn expire(self, now: MonoMs, ttl_ms: u64) -> Self {
        match self {
            Self::Fresh { value, at } if now.saturating_since(at) > ttl_ms => {
                Self::Stale { value, at }
            }
            other => other,
        }
    }

    pub fn expire_in_place(&mut self, now: MonoMs, ttl_ms: u64) {
        *self = std::mem::take(self).expire(now, ttl_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expiry_keeps_the_value_and_drops_freshness() {
        let seen = Evidence::fresh(7u8, MonoMs(100));
        let stale = seen.expire(MonoMs(250), 100);
        assert_eq!(stale, Evidence::Stale { value: 7, at: MonoMs(100) });
        assert!(stale.as_fresh().is_none());
        assert_eq!(stale.known(), Some(&7));
    }

    #[test]
    fn unknown_is_not_a_zero() {
        let missing: Evidence<u8> = Evidence::Unknown;
        assert!(missing.known().is_none());
        assert!(missing.is_unknown());
    }
}
