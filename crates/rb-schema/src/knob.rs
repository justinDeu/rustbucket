//! A tunable number with its default and the range Rust accepts for it.
//!
//! Options that tune a limit are checked twice: the collector rejects a value
//! outside the range with a message that names the field, and the consumer
//! clamps again, so a value that reached it by another road (a legacy file, a
//! test) still cannot take a limit outside the range.

/// The default of a limit and the range it may take, inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Knob {
    pub default: u64,
    pub min: u64,
    pub max: u64,
}

impl Knob {
    pub const fn new(default: u64, min: u64, max: u64) -> Self {
        Self { default, min, max }
    }

    /// `Ok` when `value` is in range, else an error that names `field`.
    pub fn check(&self, field: &str, value: u64) -> Result<(), String> {
        if (self.min..=self.max).contains(&value) {
            Ok(())
        } else {
            Err(format!(
                "{field} must be between {} and {}, got {value}",
                self.min, self.max
            ))
        }
    }

    /// `value` moved into the range.
    pub fn clamp(&self, value: u64) -> u64 {
        value.clamp(self.min, self.max)
    }

    pub const fn default_usize(&self) -> usize {
        self.default as usize
    }

    pub const fn default_u32(&self) -> u32 {
        self.default as u32
    }

    pub fn clamp_usize(&self, value: usize) -> usize {
        self.clamp(value as u64) as usize
    }

    pub fn clamp_u32(&self, value: u32) -> u32 {
        self.clamp(u64::from(value)) as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_names_the_field_and_the_range() {
        let knob = Knob::new(10, 5, 20);
        assert!(knob.check("x.y", 5).is_ok());
        assert!(knob.check("x.y", 20).is_ok());
        let err = knob.check("x.y", 21).unwrap_err();
        assert!(
            err.contains("x.y") && err.contains("5") && err.contains("20"),
            "{err}"
        );
        assert!(knob.check("x.y", 4).is_err());
    }

    #[test]
    fn clamp_stays_in_range() {
        let knob = Knob::new(10, 5, 20);
        assert_eq!((knob.clamp(0), knob.clamp(7), knob.clamp(99)), (5, 7, 20));
        assert_eq!(knob.clamp_u32(1), 5);
        assert_eq!(knob.clamp_usize(50), 20);
    }
}
