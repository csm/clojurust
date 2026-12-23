//! SSA live-variable analysis for IR register retirement.
//!
//! Phi operands are live on their predecessor edge, not in the phi destination
//! block. This keeps loop initial values out of back-edge save sets and gives
//! the interpreter exact sets for clearing obsolete registers.

use std::collections::{HashMap, HashSet};

use crate::{Block, BlockId, Inst, IrFunction, Terminator, VarId};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LiveSet {
    vars: HashSet<VarId>,
}

impl LiveSet {
    pub fn contains(&self, var: VarId) -> bool {
        self.vars.contains(&var)
    }

    pub fn iter(&self) -> impl Iterator<Item = &VarId> {
        self.vars.iter()
    }

    pub fn is_empty(&self) -> bool {
        self.vars.is_empty()
    }
}

#[derive(Debug, Clone)]
pub struct BlockLiveness {
    pub live_in: LiveSet,
    pub live_out: LiveSet,
    /// Registers to clear after each instruction.
    pub after_inst: Vec<Vec<VarId>>,
    /// Phi destinations not needed after entering this block.
    pub dead_phis: Vec<VarId>,
}

#[derive(Debug, Clone)]
pub struct Liveness {
    /// Indices into the exact function's params that can be retired by name.
    /// Empty for block-only analysis, which lacks the function tree.
    pub retirable_params: Vec<usize>,
    pub blocks: HashMap<BlockId, BlockLiveness>,
    /// Values to clear after choosing the outgoing edge.
    pub edges: HashMap<(BlockId, BlockId), Vec<VarId>>,
    /// Incoming edge values no longer needed after parallel phi copies.
    pub after_phis: HashMap<(BlockId, BlockId), Vec<VarId>>,
}

/// Analyze a complete function snapshot, including named reads in nested IR.
/// Region calls execute subfunctions with the same environment, so a named
/// read anywhere in the tree conservatively protects that parameter binding.
pub fn analyze_function(function: &IrFunction) -> Result<Liveness, String> {
    let mut result = analyze(&function.blocks)?;
    let mut reads = HashSet::new();
    let mut pending = vec![function];
    while let Some(f) = pending.pop() {
        for inst in f.blocks.iter().flat_map(|b| b.phis.iter().chain(&b.insts)) {
            if let Inst::LoadLocal(_, name) = inst {
                reads.insert(name.as_ref());
            }
        }
        pending.extend(f.subfunctions.iter());
    }
    let mut seen = HashSet::new();
    let mut duplicates = HashSet::new();
    for (name, _) in &function.params {
        if !seen.insert(name.as_ref()) {
            duplicates.insert(name.as_ref());
        }
    }
    result.retirable_params = function
        .params
        .iter()
        .enumerate()
        .filter_map(|(i, (name, _))| {
            (!reads.contains(name.as_ref()) && !duplicates.contains(name.as_ref())).then_some(i)
        })
        .collect();
    Ok(result)
}

/// Analyze SSA registers only. Parameter bindings remain conservative because
/// a block list does not include the complete function tree.
pub fn analyze(blocks: &[Block]) -> Result<Liveness, String> {
    if blocks.is_empty() {
        return Err("IR liveness: function has no blocks".into());
    }

    let by_id: HashMap<BlockId, &Block> = blocks.iter().map(|b| (b.id, b)).collect();
    let mut live_in: HashMap<BlockId, LiveSet> =
        blocks.iter().map(|b| (b.id, LiveSet::default())).collect();

    let phi_defs: HashMap<BlockId, HashSet<VarId>> = blocks
        .iter()
        .map(|b| {
            (
                b.id,
                b.phis.iter().filter_map(Inst::dst).collect::<HashSet<_>>(),
            )
        })
        .collect();

    let mut changed = true;
    while changed {
        changed = false;
        for block in blocks.iter().rev() {
            let mut live = HashSet::new();
            for succ in successors(&block.terminator) {
                let succ = by_id.get(&succ).ok_or_else(|| {
                    format!(
                        "IR liveness: block {} jumps to unknown block {}",
                        block.id.0, succ.0
                    )
                })?;
                if let Some(s_live) = live_in.get(&succ.id) {
                    for var in &s_live.vars {
                        if !phi_defs
                            .get(&succ.id)
                            .is_some_and(|defs| defs.contains(var))
                        {
                            live.insert(*var);
                        }
                    }
                }

                for phi in &succ.phis {
                    if let Inst::Phi(_, entries) = phi {
                        for (pred, var) in entries {
                            if *pred == block.id {
                                live.insert(*var);
                            }
                        }
                    }
                }
            }

            for var in terminator_uses(&block.terminator) {
                live.insert(var);
            }

            for inst in block.insts.iter().rev() {
                if let Some(dst) = inst.dst() {
                    live.remove(&dst);
                }
                live.extend(inst.uses());
            }

            let candidate = LiveSet { vars: live };
            if live_in.get(&block.id).is_some_and(|old| old == &candidate) {
                continue;
            }
            live_in.insert(block.id, candidate);
            changed = true;
        }
    }

    let mut blocks_out = HashMap::new();
    let mut edges = HashMap::new();
    for block in blocks {
        let mut live_out_vars = HashSet::new();
        for succ_id in successors(&block.terminator) {
            let succ = by_id
                .get(&succ_id)
                .ok_or_else(|| format!("IR liveness: unknown successor {}", succ_id.0))?;
            let mut edge = HashSet::new();
            if let Some(s_live) = live_in.get(&succ_id) {
                for var in &s_live.vars {
                    if !phi_defs
                        .get(&succ_id)
                        .is_some_and(|defs| defs.contains(var))
                    {
                        edge.insert(*var);
                    }
                }
            }
            for phi in &succ.phis {
                if let Inst::Phi(_, entries) = phi {
                    for (pred, var) in entries {
                        if *pred == block.id {
                            edge.insert(*var);
                        }
                    }
                }
            }
            let edge = LiveSet { vars: edge };
            live_out_vars.extend(edge.vars.iter().copied());
            edges.insert((block.id, succ_id), edge);
        }

        live_out_vars.extend(terminator_uses(&block.terminator));
        let live_out = LiveSet {
            vars: live_out_vars,
        };

        // Work backwards once, retaining only the delta at each instruction.
        // A dead destination must be retired even if it was never live.
        let mut live_after = live_out.vars.clone();
        let mut after_inst = vec![Vec::new(); block.insts.len()];
        for (index, inst) in block.insts.iter().enumerate().rev() {
            let dst = inst.dst();
            let uses = inst.uses();
            if let Some(dst) = dst
                && !live_after.contains(&dst)
            {
                after_inst[index].push(dst);
            }
            after_inst[index].extend(uses.iter().copied().filter(|v| !live_after.contains(v)));
            after_inst[index].sort_unstable_by_key(|v| v.0);
            after_inst[index].dedup();
            if let Some(dst) = dst {
                live_after.remove(&dst);
            }
            live_after.extend(uses);
        }
        let dead_phis = block
            .phis
            .iter()
            .filter_map(Inst::dst)
            .filter(|v| !live_after.contains(v))
            .collect();

        blocks_out.insert(
            block.id,
            BlockLiveness {
                live_in: live_in.get(&block.id).cloned().unwrap_or_default(),
                live_out,
                after_inst,
                dead_phis,
            },
        );
    }

    // At the edge, clear only values no longer required by that successor.
    // After copying phis, clear incoming operands that the successor no longer
    // needs. This second phase is deliberately after OSR has read the phis.
    let mut after_phis = HashMap::new();
    let mut edge_kills = HashMap::new();
    for ((from, to), live) in edges {
        let outgoing = &blocks_out[&from].live_out.vars;
        let incoming = &blocks_out[&to].live_in.vars;
        edge_kills.insert(
            (from, to),
            outgoing.difference(&live.vars).copied().collect(),
        );
        after_phis.insert(
            (from, to),
            live.vars.difference(incoming).copied().collect(),
        );
    }

    Ok(Liveness {
        retirable_params: Vec::new(),
        blocks: blocks_out,
        edges: edge_kills,
        after_phis,
    })
}

fn successors(term: &Terminator) -> Vec<BlockId> {
    match term {
        Terminator::Jump(target) => vec![*target],
        Terminator::Branch {
            then_block,
            else_block,
            ..
        } => vec![*then_block, *else_block],
        Terminator::RecurJump { target, .. } => vec![*target],
        Terminator::Return(_) | Terminator::Unreachable => vec![],
    }
}

fn terminator_uses(term: &Terminator) -> Vec<VarId> {
    match term {
        Terminator::Branch { cond, .. } => vec![*cond],
        Terminator::Return(var) => vec![*var],
        Terminator::RecurJump { args, .. } => args.clone(),
        Terminator::Jump(_) | Terminator::Unreachable => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Block, Const, IrFunction};

    // Compare instruction deltas against the original, straightforward set
    // definition, including repeated operands and destinations used as inputs.
    fn assert_matches_reference(blocks: &[Block]) {
        let actual = analyze(blocks).unwrap();
        for block in blocks {
            let data = &actual.blocks[&block.id];
            let mut after = data.live_out.vars.clone();
            for (i, inst) in block.insts.iter().enumerate().rev() {
                let mut before = after.clone();
                let mut expected = Vec::new();
                if let Some(dst) = inst.dst() {
                    before.remove(&dst);
                    if !after.contains(&dst) {
                        expected.push(dst);
                    }
                }
                before.extend(inst.uses());
                expected.extend(before.difference(&after).copied());
                expected.sort_unstable_by_key(|v| v.0);
                expected.dedup();
                assert_eq!(
                    data.after_inst[i], expected,
                    "block {:?}, instruction {i}",
                    block.id
                );
                after = before;
            }
        }
    }

    #[test]
    fn instruction_deltas_match_set_definition() {
        for seed in 0..64u32 {
            let mut f = IrFunction::new(None, None);
            let entry = f.fresh_block();
            let vars: Vec<_> = (0..24).map(|_| f.fresh_var()).collect();
            let mut state = seed + 1;
            let mut insts = Vec::new();
            for i in 0..120 {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                let a = vars[(state as usize) % vars.len()];
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                let b = vars[(state as usize) % vars.len()];
                let dst = if i % 5 == 0 { a } else { vars[i % vars.len()] };
                insts.push(Inst::CallKnown(dst, crate::KnownFn::Add, vec![a, b, a]));
            }
            f.blocks.push(Block {
                id: entry,
                phis: vec![],
                insts,
                terminator: Terminator::Return(vars[seed as usize % vars.len()]),
            });
            assert_matches_reference(&f.blocks);
        }
    }

    #[test]
    fn wide_block_retirement_is_correct() {
        let mut f = IrFunction::new(None, None);
        let entry = f.fresh_block();
        let values: Vec<_> = (0..8000).map(|_| f.fresh_var()).collect();
        let result = f.fresh_var();
        let mut insts: Vec<_> = values
            .iter()
            .map(|&v| Inst::Const(v, Const::Long(1)))
            .collect();
        insts.push(Inst::CallKnown(result, crate::KnownFn::Add, values.clone()));
        f.blocks.push(Block {
            id: entry,
            phis: vec![],
            insts,
            terminator: Terminator::Return(result),
        });
        let start = std::time::Instant::now();
        let live = analyze(&f.blocks).unwrap();
        eprintln!("wide block liveness: {:?}", start.elapsed());
        assert!(
            live.blocks[&entry].after_inst[..values.len()]
                .iter()
                .all(Vec::is_empty)
        );
        assert_eq!(live.blocks[&entry].after_inst[values.len()], values);
    }

    #[test]
    fn parameter_eligibility_includes_nested_named_reads_and_duplicates() {
        use std::sync::Arc;
        let mut root = IrFunction::new(None, None);
        let block = root.fresh_block();
        let x = root.fresh_var();
        let free = root.fresh_var();
        let duplicate_a = root.fresh_var();
        let duplicate_b = root.fresh_var();
        root.params = vec![
            (Arc::from("x"), x),
            (Arc::from("free"), free),
            (Arc::from("dup"), duplicate_a),
            (Arc::from("dup"), duplicate_b),
        ];
        root.blocks.push(Block {
            id: block,
            phis: vec![],
            insts: vec![],
            terminator: Terminator::Return(free),
        });
        let mut middle = IrFunction::new(None, None);
        let mut inner = IrFunction::new(None, None);
        let nested_block = inner.fresh_block();
        let loaded = inner.fresh_var();
        inner.blocks.push(Block {
            id: nested_block,
            phis: vec![],
            insts: vec![Inst::LoadLocal(loaded, Arc::from("x"))],
            terminator: Terminator::Return(loaded),
        });
        middle.subfunctions.push(inner);
        root.subfunctions.push(middle);
        assert_eq!(analyze_function(&root).unwrap().retirable_params, vec![1]);
        assert!(analyze(&root.blocks).unwrap().retirable_params.is_empty());
    }

    #[test]
    fn straight_line_boundaries_track_last_use() {
        let mut f = IrFunction::new(None, None);
        let entry = f.fresh_block();
        let v1 = f.fresh_var();
        let v2 = f.fresh_var();
        let v3 = f.fresh_var();
        f.blocks.push(Block {
            id: entry,
            phis: vec![],
            insts: vec![
                Inst::Const(v1, Const::Long(1)),
                Inst::Const(v2, Const::Long(2)),
                Inst::CallKnown(v3, crate::KnownFn::Add, vec![v1, v2]),
            ],
            terminator: Terminator::Return(v3),
        });

        let liveness = analyze(&f.blocks).unwrap();
        let block = &liveness.blocks[&entry];
        assert_eq!(block.after_inst.len(), 3);
        assert!(block.after_inst[0].is_empty());
        assert!(block.after_inst[1].is_empty());
        assert!(block.after_inst[2].contains(&v1));
        assert!(block.after_inst[2].contains(&v2));
        assert!(!block.after_inst[2].contains(&v3));
    }

    #[test]
    fn dead_results_and_untaken_branch_values_are_retired() {
        let mut f = IrFunction::new(None, None);
        let entry = f.fresh_block();
        let yes = f.fresh_block();
        let no = f.fresh_block();
        let cond = f.fresh_var();
        let left = f.fresh_var();
        let right = f.fresh_var();
        let unused = f.fresh_var();
        f.blocks.push(Block {
            id: entry,
            phis: vec![],
            insts: vec![
                Inst::Const(cond, Const::Bool(true)),
                Inst::Const(left, Const::Long(1)),
                Inst::Const(right, Const::Long(2)),
                Inst::Const(unused, Const::Long(3)),
            ],
            terminator: Terminator::Branch {
                cond,
                then_block: yes,
                else_block: no,
            },
        });
        f.blocks.push(Block {
            id: yes,
            phis: vec![],
            insts: vec![],
            terminator: Terminator::Return(left),
        });
        f.blocks.push(Block {
            id: no,
            phis: vec![],
            insts: vec![],
            terminator: Terminator::Return(right),
        });
        assert_matches_reference(&f.blocks);
        let live = analyze(&f.blocks).unwrap();
        assert!(live.blocks[&entry].after_inst[3].contains(&unused));
        assert!(live.edges[&(entry, yes)].contains(&right));
        assert!(live.edges[&(entry, yes)].contains(&cond));
        assert!(!live.edges[&(entry, yes)].contains(&left));
        assert!(live.edges[&(entry, no)].contains(&left));
    }

    #[test]
    fn phi_operands_are_attributed_to_predecessor_edges() {
        let mut f = IrFunction::new(None, None);
        let entry = f.fresh_block();
        let header = f.fresh_block();
        let initial = f.fresh_var();
        let next = f.fresh_var();
        let phi = f.fresh_var();
        f.blocks.push(Block {
            id: entry,
            phis: vec![],
            insts: vec![Inst::Const(initial, Const::Long(1))],
            terminator: Terminator::Jump(header),
        });
        f.blocks.push(Block {
            id: header,
            phis: vec![Inst::Phi(phi, vec![(entry, initial), (header, next)])],
            insts: vec![Inst::Const(next, Const::Long(2))],
            terminator: Terminator::RecurJump {
                target: header,
                args: vec![next],
            },
        });

        assert_matches_reference(&f.blocks);
        let liveness = analyze(&f.blocks).unwrap();
        let entry_edge = &liveness.edges[&(entry, header)];
        let back_edge = &liveness.edges[&(header, header)];
        assert!(!entry_edge.contains(&initial));
        assert!(!back_edge.contains(&next));
        assert!(liveness.after_phis[&(entry, header)].contains(&initial));
        assert!(liveness.after_phis[&(header, header)].contains(&next));
    }
}
