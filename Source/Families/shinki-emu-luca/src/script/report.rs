//! Deterministic per-script execution report.
//!
//! Every script starts from a fresh variable state seeded with a constant and
//! runs under an injected clock whose deadlines are already reached, so a
//! report depends only on the entry bytes and its package siblings. Execution
//! stops at a clean stop point, a VM error, or after [`MAX_STEPS`] visited
//! records so a script that waits on host state missing from the report cannot
//! spin forever. Nothing here reads real time or the standard library's
//! randomly seeded hasher, so two runs over the same input are equal.

use std::collections::BTreeMap;

use crate::error::LucaError;
use crate::script;
use crate::script::opcode::Sem;
use crate::script::profile::ScriptProfile;
use crate::vm::exec::{Clock, StepOutcome, Vm};
use crate::vm::message::EventKind;
use crate::vm::state::State;

/// Seed of the variable state each run starts from.
const SEED: u64 = 1;
/// Records a script may visit before it is reported as stalled.
pub const MAX_STEPS: usize = 200_000;
/// Records executed per [`Vm::step`] call.
const STEP_BUDGET: usize = 1_024;

struct Immediate;

impl Clock for Immediate {
    fn now_micros(&self) -> u64 {
        u64::MAX
    }
}

/// A clean stop point of a script.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clean {
    /// Reached a `MESSAGE` event before the stop bound.
    Message,
    /// Reached `END`.
    End,
    /// A subroutine entry reached `FARRETURN` with no caller frame.
    Return,
    /// Ran past the last record of a declaration table.
    Exhausted,
}

impl Clean {
    /// Short label used in the report.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Message => "message",
            Self::End => "end",
            Self::Return => "return",
            Self::Exhausted => "exhausted",
        }
    }
}

/// How one script stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    /// Stopped at a recorded stop point, so the script is executable.
    Clean(Clean),
    /// The VM returned an error; the string is the diagnostic category.
    Failed(String),
    /// Visited [`MAX_STEPS`] records without stopping.
    Stalled,
    /// The entry bytes are not an instruction chain; the string is the
    /// disassembly error.
    Undecodable(String),
}

impl Stop {
    /// Executability label: `clean`, `failed`, `stalled` or `undecodable`.
    pub fn status(&self) -> &'static str {
        match self {
            Self::Clean(_) => "clean",
            Self::Failed(_) => "failed",
            Self::Stalled => "stalled",
            Self::Undecodable(_) => "undecodable",
        }
    }

    /// Detail next to the status: clean stop point, error category or reason.
    pub fn detail(&self) -> String {
        match self {
            Self::Clean(clean) => clean.as_str().to_string(),
            Self::Failed(category) => category.clone(),
            Self::Stalled => "max_steps".to_string(),
            Self::Undecodable(reason) => reason.clone(),
        }
    }

    /// Whether the script reached a recorded stop point.
    pub fn is_clean(&self) -> bool {
        matches!(self, Self::Clean(_))
    }
}

/// Last visited record of a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tail {
    /// Script identity inside the run: zero for the entry itself, every script
    /// loaded by a call or jump receives the next number.
    pub script: u32,
    /// Byte offset inside that script.
    pub pos: usize,
    pub opcode: u8,
}

/// Result of running one script entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptReport {
    /// Index of the entry inside its package.
    pub entry: usize,
    /// Entry name from the name table, empty when absent.
    pub name: String,
    pub stop: Stop,
    /// Records visited across all scripts of the run.
    pub steps: usize,
    /// Last visited record; `None` when the entry did not decode.
    pub tail: Option<Tail>,
    /// Opcodes this layer did not implement, with how often the run executed
    /// them, ordered by opcode.
    pub unimplemented: Vec<(u8, usize)>,
}

/// Run one script entry and report where it stopped.
///
/// `bytes` is the raw entry payload; a payload that does not decode is
/// reported as [`Stop::Undecodable`] instead of failing the report, because
/// script packages carry a recorded number of such entries. `stop_at_message`
/// stops at the first `MESSAGE` event; when false the script continues to its
/// natural stop or the visited-record bound. `loader` resolves a script name
/// carried by `JUMP` or `FARCALL` to raw entry bytes inside the same package.
pub fn run<F>(
    entry: usize,
    name: &str,
    bytes: &[u8],
    stop_at_message: bool,
    loader: F,
) -> ScriptReport
where
    F: FnMut(&str) -> Result<Vec<u8>, LucaError> + Send + 'static,
{
    run_with(
        entry,
        name,
        bytes,
        stop_at_message,
        loader,
        &ScriptProfile::default(),
    )
}

/// Run one script entry under the active engine profile.
pub fn run_with<F>(
    entry: usize,
    name: &str,
    bytes: &[u8],
    stop_at_message: bool,
    loader: F,
    profile: &ScriptProfile,
) -> ScriptReport
where
    F: FnMut(&str) -> Result<Vec<u8>, LucaError> + Send + 'static,
{
    let decoded = match script::decode(bytes) {
        Ok(decoded) => decoded,
        Err(error) => {
            return ScriptReport {
                entry,
                name: name.to_owned(),
                stop: Stop::Undecodable(error.to_string()),
                steps: 0,
                tail: None,
                unimplemented: Vec::new(),
            };
        }
    };

    let mut vm = Vm::with_clock(State::with_seed(SEED), Immediate);
    vm.set_profile(profile.clone());
    vm.set_loader(loader);
    vm.begin(name, decoded);

    let stop = loop {
        match vm.step(STEP_BUDGET) {
            Ok(outcome) => {
                if stop_at_message
                    && vm
                        .events()
                        .iter()
                        .any(|event| matches!(event.kind, EventKind::Message(_)))
                {
                    break Stop::Clean(Clean::Message);
                }
                if outcome == StepOutcome::Ended {
                    break Stop::Clean(Clean::End);
                }
                if vm.trace().len() > MAX_STEPS {
                    break Stop::Stalled;
                }
            }
            Err(error) => {
                let tail_opcode = vm.trace().last().map(|step| step.opcode);
                if matches!(&error, LucaError::Invalid(message) if message == "return stack underflow")
                    && tail_opcode.and_then(|opcode| profile.semantic(opcode)) == Some(Sem::Farrreturn)
                {
                    break Stop::Clean(Clean::Return);
                }
                if let LucaError::Invalid(message) = &error
                    && message.contains("ran past its last instruction")
                {
                    break Stop::Clean(Clean::Exhausted);
                }
                let category = match &error {
                    LucaError::Invalid(message) if message.starts_with("expression ") => {
                        "expression"
                    }
                    _ => "other",
                };
                break Stop::Failed(category.to_string());
            }
        }
    };

    let tail = vm.trace().last().map(|step| Tail {
        script: step.script,
        pos: step.pos,
        opcode: step.opcode,
    });
    let unimplemented = vm
        .unimplemented()
        .iter()
        .map(|(&opcode, &hits)| (opcode, hits))
        .collect();

    ScriptReport {
        entry,
        name: name.to_owned(),
        stop,
        steps: vm.trace().len(),
        tail,
        unimplemented,
    }
}

/// Aggregate totals over per-script reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    /// Entries reported, including undecodable ones.
    pub scripts: usize,
    pub clean: usize,
    pub failed: usize,
    pub stalled: usize,
    pub undecodable: usize,
    /// Records visited across all runs.
    pub steps: usize,
    /// Unimplemented opcodes merged across all runs, ordered by hit count
    /// descending and then opcode ascending so two runs render the same order.
    pub unimplemented: Vec<(u8, usize)>,
}

impl Summary {
    /// Total number of unimplemented opcode hits.
    pub fn unimplemented_total(&self) -> usize {
        self.unimplemented.iter().map(|(_, hits)| *hits).sum()
    }
}

/// Merge per-script reports into totals.
pub fn summarize(reports: &[ScriptReport]) -> Summary {
    let mut summary = Summary {
        scripts: reports.len(),
        clean: 0,
        failed: 0,
        stalled: 0,
        undecodable: 0,
        steps: 0,
        unimplemented: Vec::new(),
    };
    let mut hits: BTreeMap<u8, usize> = BTreeMap::new();

    for report in reports {
        match report.stop {
            Stop::Clean(_) => summary.clean += 1,
            Stop::Failed(_) => summary.failed += 1,
            Stop::Stalled => summary.stalled += 1,
            Stop::Undecodable(_) => summary.undecodable += 1,
        }
        summary.steps += report.steps;
        for &(opcode, count) in &report.unimplemented {
            *hits.entry(opcode).or_insert(0) += count;
        }
    }

    let mut unimplemented: Vec<(u8, usize)> = hits.into_iter().collect();
    unimplemented.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
    summary.unimplemented = unimplemented;
    summary
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::{Instr, script as encode_script};

    const END: u8 = 25;
    const MESSAGE: u8 = 36;

    /// A `MESSAGE` record with a voice id and three empty text slots.
    fn message(voice_id: u16) -> Instr {
        let mut body = voice_id.to_le_bytes().to_vec();
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.extend_from_slice(&0u16.to_le_bytes());
        body.push(0x0b);
        let mut params = vec![0u8; 4];
        params.extend_from_slice(&body);
        Instr::new(MESSAGE, 3, params)
    }

    fn run_all(stop_at_message: bool) -> Vec<ScriptReport> {
        let clean = encode_script(&[Instr::new(END, 0, Vec::new())]);
        let unknown = encode_script(&[
            Instr::new(251, 0, Vec::new()),
            Instr::new(251, 0, Vec::new()),
            Instr::new(250, 0, Vec::new()),
            Instr::new(END, 0, Vec::new()),
        ]);
        let message_script = encode_script(&[message(1), Instr::new(END, 0, Vec::new())]);
        let broken = vec![0u8; 2];
        let loader = |_: &str| Err(LucaError::NotFound);

        vec![
            run(0, "clean", &clean, stop_at_message, loader),
            run(1, "unknown", &unknown, stop_at_message, loader),
            run(2, "message", &message_script, stop_at_message, loader),
            run(3, "broken", &broken, stop_at_message, loader),
        ]
    }

    #[test]
    fn report_is_stable_across_runs() {
        let first = run_all(true);
        let second = run_all(true);
        assert_eq!(first, second, "two runs over the same input must agree");

        assert_eq!(first[0].stop, Stop::Clean(Clean::End));
        assert_eq!(first[1].stop, Stop::Clean(Clean::End));
        assert_eq!(first[2].stop, Stop::Clean(Clean::Message));
        assert!(matches!(first[3].stop, Stop::Undecodable(_)));
        assert_eq!(first[3].steps, 0);
        assert_eq!(first[3].tail, None);

        // The stuck point fields describe the last record visited.
        let tail = first[1].tail.expect("a clean script visits records");
        assert_eq!(tail.opcode, END);
        assert_eq!(tail.pos, 12);

        // Merged unimplemented hits sort by count descending, then opcode.
        let summary = summarize(&first);
        assert_eq!(summary, summarize(&second));
        assert_eq!(summary.unimplemented, vec![(251, 2), (250, 1)]);
        assert_eq!(summary.unimplemented_total(), 3);
        assert_eq!(
            (summary.scripts, summary.clean, summary.failed, summary.stalled, summary.undecodable),
            (4, 3, 0, 0, 1)
        );

        // Without the message stop the message script runs on to END.
        let all = run_all(false);
        assert_eq!(all[2].stop, Stop::Clean(Clean::End));
        assert_eq!(all[2], run_all(false)[2]);
    }
}
