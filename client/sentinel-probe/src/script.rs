//! What happens on a scripted call, and when.
//!
//! `fake-call` and the microphone injector are separate processes given the same script
//! and the same start time, so each works out its own part from it.

use anyhow::{bail, Context};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Both sides speak.
    Talk,
    /// Only the borrower speaks.
    Far,
    /// Only the agent speaks.
    Near,
    /// Nobody speaks; the call stays up.
    Quiet,
    /// The application lets go of the microphone but keeps playing.
    Hold,
    /// No call: neither microphone nor speaker in use.
    Idle,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Script {
    steps: Vec<(Step, u64)>,
}

pub const USAGE: &str = "\
Steps, in order, times in seconds:
  --talk S     both sides speak
  --far S      only the borrower speaks
  --near S     only the agent speaks
  --quiet S    nobody speaks, the call stays up
  --hold S     the microphone is released, the speaker stays on
  --hangup     microphone and speaker are released
  --idle S     stay hung up, then carry on with the next step";

impl Script {
    /// Take the script's arguments out of `args`, leaving the rest in order.
    pub fn take(args: &mut Vec<String>) -> anyhow::Result<Script> {
        let mut steps = Vec::new();
        let mut rest = Vec::new();
        let mut it = std::mem::take(args).into_iter();
        while let Some(a) = it.next() {
            let step = match a.as_str() {
                "--talk" => Step::Talk,
                "--far" => Step::Far,
                "--near" => Step::Near,
                "--quiet" => Step::Quiet,
                "--hold" => Step::Hold,
                "--idle" => Step::Idle,
                // Releasing everything is what `Idle` starts with.
                "--hangup" => {
                    steps.push((Step::Idle, 0));
                    continue;
                }
                _ => {
                    rest.push(a);
                    continue;
                }
            };
            let v = it.next().with_context(|| format!("{a} needs a number of seconds"))?;
            let secs: f64 = v.parse().with_context(|| format!("{a} {v}"))?;
            if !(0.0..=86_400.0).contains(&secs) {
                bail!("{a} {v}: out of range");
            }
            steps.push((step, (secs * 1000.0) as u64));
        }
        *args = rest;
        Ok(Script { steps })
    }

    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    pub fn to_args(&self) -> Vec<String> {
        self.steps
            .iter()
            .flat_map(|(step, ms)| {
                let name = match step {
                    Step::Idle if *ms == 0 => return vec!["--hangup".to_string()],
                    Step::Talk => "--talk",
                    Step::Far => "--far",
                    Step::Near => "--near",
                    Step::Quiet => "--quiet",
                    Step::Hold => "--hold",
                    Step::Idle => "--idle",
                };
                vec![name.to_string(), format!("{}", *ms as f64 / 1000.0)]
            })
            .collect()
    }

    pub fn duration_ms(&self) -> u64 {
        self.steps.iter().map(|s| s.1).sum()
    }

    fn spans(&self, on: impl Fn(Step) -> bool) -> Vec<(u64, u64)> {
        let mut out: Vec<(u64, u64)> = Vec::new();
        let mut t = 0;
        for &(step, ms) in &self.steps {
            let end = t + ms;
            if on(step) && ms > 0 {
                match out.last_mut() {
                    Some(last) if last.1 == t => last.1 = end,
                    _ => out.push((t, end)),
                }
            }
            t = end;
        }
        out
    }

    /// When the borrower speaks, as `(start, end)` milliseconds into the script.
    pub fn far(&self) -> Vec<(u64, u64)> {
        self.spans(|s| matches!(s, Step::Talk | Step::Far))
    }
    /// When the agent speaks.
    pub fn near(&self) -> Vec<(u64, u64)> {
        self.spans(|s| matches!(s, Step::Talk | Step::Near))
    }
    /// When the application holds the microphone.
    pub fn mic(&self) -> Vec<(u64, u64)> {
        self.spans(|s| !matches!(s, Step::Hold | Step::Idle))
    }
    /// When the application has a playing stream.
    pub fn speaker(&self) -> Vec<(u64, u64)> {
        self.spans(|s| s != Step::Idle)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> (Script, Vec<String>) {
        let mut args: Vec<String> = s.split_whitespace().map(str::to_string).collect();
        let script = Script::take(&mut args).unwrap();
        (script, args)
    }

    #[test]
    fn each_side_gets_its_own_timeline_from_one_script() {
        let (s, rest) =
            parse("--mic Cable --talk 8 --far 12 --talk 5 --hold 1.5 --near 2 --hangup --idle 3 --quiet 1");
        assert_eq!(rest, ["--mic", "Cable"]);
        assert_eq!(s.far(), [(0, 25_000)]);
        assert_eq!(s.near(), [(0, 8_000), (20_000, 25_000), (26_500, 28_500)]);
        assert_eq!(s.mic(), [(0, 25_000), (26_500, 28_500), (31_500, 32_500)]);
        assert_eq!(s.speaker(), [(0, 28_500), (31_500, 32_500)]);
        assert_eq!(s.duration_ms(), 32_500);
    }

    #[test]
    fn a_script_survives_being_passed_to_a_child_process() {
        let (s, _) = parse("--talk 8.25 --hold 1 --hangup --idle 2 --near 3");
        let (again, rest) = parse(&s.to_args().join(" "));
        assert_eq!(again, s);
        assert!(rest.is_empty());
    }

    #[test]
    fn a_step_without_a_time_is_refused() {
        assert!(Script::take(&mut vec!["--talk".into()]).is_err());
        assert!(Script::take(&mut vec!["--talk".into(), "x".into()]).is_err());
    }
}
