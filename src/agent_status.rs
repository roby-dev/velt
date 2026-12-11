//! Tracks whether the CLI agent running in a session is working, idle, or waiting for the user.
//!
//! Agents give no common "busy" signal (claude retitles the window, agy and pi only redraw), so
//! activity is read from the output itself: a burst of output that lasts long enough means the
//! agent is working, and the burst ending means its turn is over.

use std::time::{Duration, Instant};

/// Output arriving this soon after a keystroke is treated as the echo of what the user typed.
pub const ECHO_WINDOW: Duration = Duration::from_millis(500);
/// A gap in output longer than this ends a burst.
pub const QUIET_GAP: Duration = Duration::from_millis(1500);
/// A burst must last this long to count as work, so a lone redraw does not flash "working".
pub const MIN_BURST: Duration = Duration::from_millis(800);

/// What the agent in a session is doing, as shown in the sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentActivity {
    Working,
    Idle,
    /// Finished a turn while the user was looking at another session.
    NeedsYou,
}

/// Returns the agent name for a program running under a session's shell, if it is one.
pub fn agent_name(program: &str) -> Option<&'static str> {
    Some(match program {
        "claude" => "claude",
        "agy" | "agy-cli" | "antigravity" => "agy",
        "codex" => "codex",
        "opencode" => "opencode",
        "gemini" => "gemini",
        "pi" => "pi",
        "aider" => "aider",
        _ => return None,
    })
}

#[derive(Debug, Default)]
pub struct AgentTracker {
    agent: Option<&'static str>,
    last_input: Option<Instant>,
    burst_start: Option<Instant>,
    last_output: Option<Instant>,
    working: bool,
    needs_you: bool,
}

impl AgentTracker {
    /// The agent currently detected in the session, if any.
    pub fn agent(&self) -> Option<&'static str> {
        self.agent
    }

    pub fn activity(&self) -> Option<AgentActivity> {
        self.agent?;
        Some(if self.working {
            AgentActivity::Working
        } else if self.needs_you {
            AgentActivity::NeedsYou
        } else {
            AgentActivity::Idle
        })
    }

    /// Sets the detected agent; losing it (the agent exited) clears every state.
    pub fn set_agent(&mut self, agent: Option<&'static str>) {
        if agent.is_none() {
            *self = Self {
                last_input: self.last_input,
                ..Self::default()
            };
        } else {
            self.agent = agent;
        }
    }

    pub fn on_input(&mut self, now: Instant) {
        self.last_input = Some(now);
    }

    pub fn on_output(&mut self, now: Instant) {
        if self
            .last_input
            .is_some_and(|t| now.saturating_duration_since(t) < ECHO_WINDOW)
        {
            return;
        }
        let continues = self
            .last_output
            .is_some_and(|t| now.saturating_duration_since(t) <= QUIET_GAP);
        if !continues {
            self.burst_start = Some(now);
        }
        self.last_output = Some(now);
    }

    /// Re-evaluates the state at `now`. `viewed` is whether the user is looking at this session,
    /// which clears "needs you". Returns `true` when the visible activity changed.
    pub fn tick(&mut self, now: Instant, viewed: bool) -> bool {
        let before = self.activity();
        let in_burst = self
            .last_output
            .is_some_and(|t| now.saturating_duration_since(t) <= QUIET_GAP);
        let long_enough = match (self.burst_start, self.last_output) {
            (Some(start), Some(last)) => last.saturating_duration_since(start) >= MIN_BURST,
            _ => false,
        };
        let working = self.agent.is_some() && in_burst && long_enough;
        if self.working && !working && !viewed {
            self.needs_you = true;
        }
        self.working = working;
        if viewed || working {
            self.needs_you = false;
        }
        self.activity() != before
    }

    /// Whether the event loop should keep ticking to notice the end of a burst.
    pub fn needs_ticks(&self) -> bool {
        self.agent.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(base: Instant, n: u64) -> Instant {
        base + Duration::from_millis(n)
    }

    /// Feeds output every 200ms between `from` and `to` (milliseconds after `t0`).
    fn stream(t: &mut AgentTracker, t0: Instant, from: u64, to: u64) {
        let mut at = from;
        while at <= to {
            t.on_output(ms(t0, at));
            at += 200;
        }
    }

    #[test]
    fn no_agent_means_no_activity() {
        let t0 = Instant::now();
        let mut t = AgentTracker::default();
        stream(&mut t, t0, 0, 3000);
        t.tick(ms(t0, 3000), true);
        assert_eq!(t.activity(), None);
    }

    #[test]
    fn sustained_output_is_working_and_silence_is_idle() {
        let t0 = Instant::now();
        let mut t = AgentTracker::default();
        t.set_agent(Some("agy"));
        t.tick(t0, true);
        assert_eq!(t.activity(), Some(AgentActivity::Idle));

        stream(&mut t, t0, 1000, 3000);
        assert!(t.tick(ms(t0, 3000), true));
        assert_eq!(t.activity(), Some(AgentActivity::Working));

        // Still working inside the quiet gap, idle after it
        t.tick(ms(t0, 4000), true);
        assert_eq!(t.activity(), Some(AgentActivity::Working));
        assert!(t.tick(ms(t0, 4600), true));
        assert_eq!(t.activity(), Some(AgentActivity::Idle));
    }

    #[test]
    fn a_lone_redraw_does_not_count_as_work() {
        let t0 = Instant::now();
        let mut t = AgentTracker::default();
        t.set_agent(Some("claude"));
        t.on_output(ms(t0, 1000));
        assert!(!t.tick(ms(t0, 1100), true));
        assert_eq!(t.activity(), Some(AgentActivity::Idle));
    }

    #[test]
    fn echo_of_typing_does_not_count_as_work() {
        let t0 = Instant::now();
        let mut t = AgentTracker::default();
        t.set_agent(Some("claude"));
        let mut at = 0;
        while at <= 3000 {
            t.on_input(ms(t0, at));
            t.on_output(ms(t0, at + 30));
            at += 150;
        }
        t.tick(ms(t0, 3100), true);
        assert_eq!(t.activity(), Some(AgentActivity::Idle));
    }

    #[test]
    fn finishing_while_unviewed_needs_you_until_viewed() {
        let t0 = Instant::now();
        let mut t = AgentTracker::default();
        t.set_agent(Some("pi"));
        stream(&mut t, t0, 0, 2000);
        t.tick(ms(t0, 2000), false);
        assert_eq!(t.activity(), Some(AgentActivity::Working));

        t.tick(ms(t0, 4000), false);
        assert_eq!(t.activity(), Some(AgentActivity::NeedsYou));
        t.tick(ms(t0, 6000), false);
        assert_eq!(t.activity(), Some(AgentActivity::NeedsYou));

        assert!(t.tick(ms(t0, 6100), true));
        assert_eq!(t.activity(), Some(AgentActivity::Idle));
    }

    #[test]
    fn finishing_while_viewed_is_just_idle() {
        let t0 = Instant::now();
        let mut t = AgentTracker::default();
        t.set_agent(Some("claude"));
        stream(&mut t, t0, 0, 2000);
        t.tick(ms(t0, 2000), true);
        t.tick(ms(t0, 4000), true);
        assert_eq!(t.activity(), Some(AgentActivity::Idle));
    }

    #[test]
    fn agent_exit_clears_state() {
        let t0 = Instant::now();
        let mut t = AgentTracker::default();
        t.set_agent(Some("claude"));
        stream(&mut t, t0, 0, 2000);
        t.tick(ms(t0, 2000), false);
        t.set_agent(None);
        assert_eq!(t.activity(), None);
        assert!(!t.needs_ticks());
    }

    #[test]
    fn agent_names_map_programs() {
        assert_eq!(agent_name("claude"), Some("claude"));
        assert_eq!(agent_name("antigravity"), Some("agy"));
        assert_eq!(agent_name("pwsh"), None);
        assert_eq!(agent_name("node"), None);
    }
}
