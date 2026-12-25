//! Video quality levels, and the choice of one that the connection can carry.

use clap::ValueEnum;
use tokio::time::{Duration, Instant};

/// The ROLA app's EBO SE quality levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Level {
    Auto,
    High,
    Medium,
    Low,
}

impl Level {
    /// The channel and the bitrate that select the level.
    #[must_use]
    pub const fn pair(self) -> (i32, i32) {
        match self {
            Self::Auto => (0, 0),
            Self::High => (1, 4096),
            Self::Medium => (3, 1500),
            Self::Low => (3, 768),
        }
    }

    /// The level a channel/bitrate pair belongs to, if any.
    #[must_use]
    pub fn from_pair(pair: (i32, i32)) -> Option<Self> {
        Self::value_variants()
            .iter()
            .copied()
            .find(|level| level.pair() == pair)
    }
}

const WINDOW: Duration = Duration::from_millis(500);
/// The delay, in milliseconds, that lowers the quality.
const LATE: i32 = 200;
/// The robot restarts its clock with its encoder. A difference this large is that.
const CLOCK_RESTARTED: u32 = 60_000;
/// Windows without delay before the quality is raised. A still picture is never
/// late, so a short time says little about the connection.
const RAISE_AFTER: u32 = 600;

/// Chooses between medium and low, which have the same picture size, from how
/// late the video arrives.
pub struct Adaptive {
    level: Level,
    /// The shortest delay so far. It includes the offset between both clocks.
    base: Option<u32>,
    /// The shortest delay of this window, relative to `base`.
    shortest: i32,
    window: Instant,
    calm: u32,
}

impl Adaptive {
    pub const START: Level = Level::Medium;

    #[must_use]
    pub fn new(now: Instant) -> Self {
        Self {
            level: Self::START,
            base: None,
            shortest: i32::MAX,
            window: now,
            calm: 0,
        }
    }

    /// Take in a frame and its delay in milliseconds. Returns the level to
    /// change to, if any.
    pub fn frame(&mut self, now: Instant, delay: u32) -> Option<Level> {
        let since = |base: u32| delay.wrapping_sub(base).cast_signed();
        let base = self
            .base
            .filter(|base| since(*base).unsigned_abs() < CLOCK_RESTARTED)
            .unwrap_or(delay);
        self.base = Some(base);
        self.shortest = self.shortest.min(since(base));
        if now - self.window < WINDOW {
            return None;
        }
        self.window = now;
        let late = std::mem::replace(&mut self.shortest, i32::MAX);
        // One millisecond a window follows the drift between both clocks.
        self.base = Some(base.wrapping_add_signed(late.min(1)));

        self.calm = if late > LATE { 0 } else { self.calm + 1 };
        let level = match self.calm {
            0 => Level::Low,
            RAISE_AFTER.. => Level::Medium,
            _ => self.level,
        };
        (std::mem::replace(&mut self.level, level) != level).then_some(level)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed `seconds` of video at 30 frames a second, each `delay` late.
    fn play(adaptive: &mut Adaptive, now: &mut Instant, seconds: u32, delay: u32) -> Vec<Level> {
        (0..seconds * 30)
            .filter_map(|_| {
                *now += Duration::from_millis(34);
                adaptive.frame(*now, delay)
            })
            .collect()
    }

    #[test]
    fn quality_follows_the_delay() {
        let mut now = Instant::now();
        let mut adaptive = Adaptive::new(now);
        // The clocks differ, and the difference wraps.
        let on_time = u32::MAX - 100;
        assert_eq!(play(&mut adaptive, &mut now, 10, on_time), []);
        assert_eq!(
            play(&mut adaptive, &mut now, 5, on_time.wrapping_add(900)),
            [Level::Low]
        );
        assert_eq!(play(&mut adaptive, &mut now, 60, on_time), []);
        assert_eq!(play(&mut adaptive, &mut now, 300, on_time), [Level::Medium]);
    }

    #[test]
    fn clock_drift_is_not_a_delay() {
        let mut now = Instant::now();
        let mut adaptive = Adaptive::new(now);
        for minute in 0..120 {
            assert_eq!(play(&mut adaptive, &mut now, 60, minute * 20), []);
        }
    }

    #[test]
    fn a_restarted_clock_is_not_a_delay() {
        let mut now = Instant::now();
        let mut adaptive = Adaptive::new(now);
        for delay in [5_000_000, 9_000_000, 1_000] {
            assert_eq!(play(&mut adaptive, &mut now, 10, delay), []);
        }
    }

    #[test]
    fn a_pair_names_its_level() {
        assert_eq!(Level::from_pair((3, 768)), Some(Level::Low));
        assert_eq!(Level::from_pair((9, 9)), None);
    }
}
