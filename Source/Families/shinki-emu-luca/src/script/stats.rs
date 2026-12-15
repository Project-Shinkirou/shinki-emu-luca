//! Aggregation over disassembled instruction streams.
//!
//! The counters are package-independent: a caller feeds every script body it
//! accepts and keeps its own list of rejected entries. Keeping the two apart
//! means a histogram can never silently include the records decoded before a
//! chain broke, which is what a recorded total is compared against.

use super::{DisassemblyError, next_instruction};

/// Per-opcode counters and the instruction total.
#[derive(Clone, Debug)]
pub struct Stats {
    instruction_total: u64,
    opcodes: [u64; 256],
}

impl Default for Stats {
    fn default() -> Self {
        Self {
            instruction_total: 0,
            opcodes: [0; 256],
        }
    }
}

impl Stats {
    /// Count every record of one script body.
    ///
    /// On failure the records decoded before the break are discarded: a partial
    /// chain is an invalid entry, not a shorter script, so it must not move the
    /// histogram.
    pub fn record_script(&mut self, body: &[u8]) -> Result<u64, DisassemblyError> {
        let mut counts = [0u64; 256];
        let mut pos = 0usize;
        let mut count = 0u64;
        while pos < body.len() {
            let instruction = next_instruction(body, pos)?;
            pos = instruction.next_pos(body.len());
            counts[usize::from(instruction.opcode)] += 1;
            count += 1;
        }
        for (total, add) in self.opcodes.iter_mut().zip(counts) {
            *total += add;
        }
        self.instruction_total += count;
        Ok(count)
    }

    pub fn instruction_total(&self) -> u64 {
        self.instruction_total
    }

    pub fn opcode_count(&self, opcode: u8) -> u64 {
        self.opcodes[usize::from(opcode)]
    }

    /// Number of opcodes that occurred at least once.
    pub fn distinct_opcodes(&self) -> usize {
        self.opcodes.iter().filter(|count| **count > 0).count()
    }

    /// `(opcode, count)` pairs in descending count order, ties broken by the
    /// lower opcode so two runs report the same order.
    pub fn histogram(&self) -> Vec<(u8, u64)> {
        let mut pairs: Vec<(u8, u64)> = self
            .opcodes
            .iter()
            .enumerate()
            .filter(|(_, count)| **count > 0)
            .map(|(opcode, count)| (opcode as u8, *count))
            .collect();
        pairs.sort_by(|left, right| right.1.cmp(&left.1).then(left.0.cmp(&right.0)));
        pairs
    }
}

#[cfg(test)]
mod tests {
    use crate::fixtures::{Instr, script};

    use super::*;

    fn body() -> Vec<u8> {
        script(&[
            Instr::new(36, 1, vec![1, 0]),
            Instr::new(36, 1, vec![1, 0]),
            Instr::new(74, 0, vec![0, 0, 0, 0]),
            Instr::new(0, 0, vec![0, 0, 0, 0]),
        ])
    }

    #[test]
    fn stats_matches_recorded_histogram() {
        let mut stats = Stats::default();
        assert_eq!(stats.record_script(&body()).expect("valid script"), 4);

        assert_eq!(stats.instruction_total(), 4);
        assert_eq!(stats.opcode_count(36), 2);
        assert_eq!(stats.opcode_count(74), 1);
        assert_eq!(stats.opcode_count(0), 1);
        assert_eq!(stats.opcode_count(124), 0);
        assert_eq!(stats.distinct_opcodes(), 3);

        assert_eq!(stats.histogram(), vec![(36, 2), (0, 1), (74, 1)]);
    }

    #[test]
    fn failed_script_leaves_the_histogram_untouched() {
        let mut stats = Stats::default();
        stats.record_script(&body()).expect("valid script");
        let before = stats.histogram();

        // Valid records followed by a len below the header.
        let broken = [4u8, 0, 36, 1, 3, 0, 0, 0];
        assert!(stats.record_script(&broken).is_err());
        assert_eq!(stats.instruction_total(), 4, "partial chains do not count");
        assert_eq!(stats.histogram(), before);

        // The same counter keeps aggregating across entries.
        stats.record_script(&body()).expect("valid script");
        assert_eq!(stats.instruction_total(), 8);
        assert_eq!(stats.opcode_count(36), 4);
    }
}
