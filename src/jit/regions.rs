//! Choosing which slots are kept in registers. Each outermost loop of a function
//! is a region with its own choice, as is everything outside loops, so that
//! separate loops do not compete for registers. Control passing between regions
//! writes the old registers to the frame and loads the new ones.
//!
//! A function with only one loop is left as a single region: there is nothing
//! for the loop to compete with, and changing over would cost every call of,
//! say, a recursive function.

use std::collections::HashMap;

use super::{asm, targets};
use crate::compile::Op;

pub(super) struct Regions {
    /// The region of each op; 0 is outside any loop.
    of: Vec<usize>,
    /// The (slot, register) pairs of each region.
    registers: Vec<Vec<(u32, u8)>>,
}

impl Regions {
    /// The regions of `ops`, with nothing in registers yet.
    pub(super) fn find(ops: &[Op]) -> Regions {
        // Where the furthest reaching loop starting at each op ends.
        let mut end = vec![None; ops.len()];
        for (i, op) in ops.iter().enumerate() {
            for target in targets(op) {
                let target = target as usize;
                if target <= i {
                    end[target] = end[target].max(Some(i));
                }
            }
        }
        // Loops that overlap, by nesting or otherwise, make one region.
        let mut of = Vec::with_capacity(ops.len());
        let (mut count, mut until) = (0, None);
        for (i, &loop_end) in end.iter().enumerate() {
            if loop_end.is_some() && until < Some(i) {
                count += 1;
            }
            until = until.max(loop_end);
            of.push(if until >= Some(i) { count } else { 0 });
        }
        if count < 2 {
            of.iter_mut().for_each(|region| *region = 0);
            count = 0;
        }
        Regions { of, registers: vec![vec![]; count + 1] }
    }

    pub(super) fn of(&self, op: usize) -> usize {
        self.of.get(op).copied().unwrap_or(0)
    }

    pub(super) fn registers(&self, region: usize) -> Vec<(u32, u8)> {
        self.registers[region].clone()
    }

    /// Gives each region's registers to its most used slots.
    pub(super) fn allocate(&mut self, uses: &HashMap<(usize, u32), u64>) {
        let mut slots: Vec<Vec<(u64, u32)>> = vec![vec![]; self.registers.len()];
        for (&(region, slot), &n) in uses {
            // Fewer uses would not repay saving and restoring around calls.
            if n > 2 {
                slots[region].push((n, slot));
            }
        }
        for (registers, mut slots) in self.registers.iter_mut().zip(slots) {
            slots.sort_by_key(|&(n, slot)| (std::cmp::Reverse(n), slot));
            let pairs = slots.iter().zip(asm::PINNABLE).map(|(&(_, slot), r)| (slot, r));
            *registers = pairs.collect();
        }
    }
}
