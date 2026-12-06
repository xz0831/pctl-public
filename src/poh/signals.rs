//! A loop is a bounded sequence of observed compactions, interrupted by actual tool use.
use super::harness::Activity;
use std::{collections::VecDeque, time::Duration};

enum PhaseRule {
    Limited,
    Heavy,
    Tool,
    Quiet,
    Active,
}
const PHASE_RULES: [PhaseRule; 5] = [
    PhaseRule::Limited,
    PhaseRule::Heavy,
    PhaseRule::Tool,
    PhaseRule::Quiet,
    PhaseRule::Active,
];
pub fn phase(stream: &super::harness::Stream, heavy: bool, quiet: bool) -> super::ledger::Phase {
    use super::ledger::{Phase, Terminal};
    PHASE_RULES
        .iter()
        .find_map(|rule| match rule {
            PhaseRule::Limited => {
                (stream.terminal == Some(Terminal::Limited)).then(|| Phase::Limited {
                    until: stream.until.clone().or_else(|| stream.retry.clone()),
                })
            }
            PhaseRule::Heavy => heavy.then_some(Phase::WaitingHeavy),
            PhaseRule::Tool => stream
                .tools
                .values()
                .next()
                .map(|name| Phase::Tool { name: name.clone() }),
            PhaseRule::Quiet => quiet.then_some(Phase::Quiet),
            PhaseRule::Active => Some(Phase::Active),
        })
        .expect("phase policy is total")
}

pub struct LoopWatch {
    threshold: u32,
    window: Duration,
    compactions: VecDeque<Duration>,
    recorded: bool,
}
impl LoopWatch {
    pub fn new(threshold: u32, window: Duration) -> Self {
        Self {
            threshold,
            window,
            compactions: VecDeque::new(),
            recorded: false,
        }
    }
    pub fn observe(&mut self, event: Activity, elapsed: Duration) -> Option<Duration> {
        if self.recorded || self.threshold == 0 {
            return None;
        }
        if event == Activity::Tool {
            self.compactions.clear();
        }
        if event != Activity::Compaction {
            return None;
        }
        while self
            .compactions
            .front()
            .is_some_and(|time| elapsed.saturating_sub(*time) > self.window)
        {
            self.compactions.pop_front();
        }
        self.compactions.push_back(elapsed);
        if self.compactions.len() >= self.threshold as usize {
            self.recorded = true;
            self.compactions.front().copied()
        } else {
            None
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use Activity::{Compaction, Other, Tool};
    #[test]
    fn compactions_within_window_emit_once_even_with_other_events() {
        let mut watch = LoopWatch::new(3, Duration::from_secs(1200));
        for (activity, secs) in [
            (Compaction, 0),
            (Other, 10),
            (Compaction, 100),
            (Other, 200),
        ] {
            assert_eq!(watch.observe(activity, Duration::from_secs(secs)), None);
        }
        assert_eq!(
            watch.observe(Compaction, Duration::from_secs(1200)),
            Some(Duration::ZERO)
        );
        assert_eq!(watch.observe(Tool, Duration::from_secs(1201)), None);
        for secs in 1202..1206 {
            assert_eq!(watch.observe(Compaction, Duration::from_secs(secs)), None);
        }
    }
    #[test]
    fn tool_use_expiry_and_zero_suppress_the_signal() {
        let mut watch = LoopWatch::new(3, Duration::from_secs(20));
        for (activity, secs) in [
            (Compaction, 0),
            (Compaction, 1),
            (Tool, 2),
            (Compaction, 3),
            (Compaction, 4),
            (Compaction, 25),
            (Other, 26),
            (Compaction, 27),
        ] {
            assert_eq!(watch.observe(activity, Duration::from_secs(secs)), None);
        }
        assert_eq!(
            watch.observe(Compaction, Duration::from_secs(28)),
            Some(Duration::from_secs(25))
        );
        let mut disabled = LoopWatch::new(0, Duration::from_secs(20));
        for _ in 0..5 {
            assert_eq!(disabled.observe(Compaction, Duration::ZERO), None);
        }
    }
}
