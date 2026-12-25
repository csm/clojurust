//! Non-mutating SSA operand liveness for sharing across execution tiers.
//!
//! Phi inputs belong to predecessor edges. Boundaries describe operand uses,
//! not a complete GC root map: environment names, borrowed argument storage,
//! allocation frames, OSR state, and native pointer ownership need separate
//! handoff rules before an executor may retire roots.
use crate::{Block, BlockId, Inst, IrFunction, Terminator, VarId};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub type LiveSet = HashSet<VarId>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LivenessError {
    DuplicateBlock(BlockId),
    MissingSuccessor {
        from: BlockId,
        to: BlockId,
    },
    NonPhiInHeader(BlockId),
    PhiInBody(BlockId),
    InvalidPhiPredecessor {
        block: BlockId,
        predecessor: BlockId,
    },
    MissingPhiInput {
        block: BlockId,
        predecessor: BlockId,
    },
    DuplicatePhiInput {
        block: BlockId,
        predecessor: BlockId,
    },
    RecurPhiMismatch {
        from: BlockId,
        to: BlockId,
    },
}

#[derive(Debug, Clone)]
pub struct BlockLiveness {
    /// Registers to clear after each instruction. Calls with an owned-argument
    /// handoff can also clear these before entering the callee.
    pub after_inst: Vec<Vec<VarId>>,
    pub dead_phis: Vec<VarId>,
    pub outgoing: HashMap<BlockId, EdgeRetirement>,
}

#[derive(Debug, Clone)]
pub struct EdgeRetirement {
    /// Registers dead once this successor is selected.
    pub before_phis: Vec<VarId>,
    /// Incoming operands dead once the successor's phis have been copied.
    pub after_phis: Vec<VarId>,
}

#[derive(Debug, Clone)]
pub struct Liveness {
    pub blocks: HashMap<BlockId, BlockLiveness>,
    pub unused_params: Vec<VarId>,
    /// Implicit reads in this function and subfunctions that may share its
    /// environment, such as the target of a region call.
    pub local_reads: HashSet<Arc<str>>,
}

struct Solved<'a> {
    by_id: HashMap<BlockId, &'a Block>,
    live_in: HashMap<BlockId, LiveSet>,
}

/// Solve without evaluating instructions or modifying the IR. Reject
/// malformed control-flow/phi metadata rather than returning optimistic sets.
fn solve(blocks: &[Block]) -> Result<Solved<'_>, LivenessError> {
    let mut by_id = HashMap::new();
    for block in blocks {
        if by_id.insert(block.id, block).is_some() {
            return Err(LivenessError::DuplicateBlock(block.id));
        }
    }
    let mut predecessors: HashMap<BlockId, HashSet<BlockId>> =
        blocks.iter().map(|b| (b.id, HashSet::new())).collect();
    for block in blocks {
        for successor in successors(&block.terminator) {
            let Some(preds) = predecessors.get_mut(&successor) else {
                return Err(LivenessError::MissingSuccessor {
                    from: block.id,
                    to: successor,
                });
            };
            preds.insert(block.id);
        }
    }
    for block in blocks {
        if block.insts.iter().any(|i| matches!(i, Inst::Phi(..))) {
            return Err(LivenessError::PhiInBody(block.id));
        }
        for phi in &block.phis {
            let Inst::Phi(_, entries) = phi else {
                return Err(LivenessError::NonPhiInHeader(block.id));
            };
            let mut seen = HashSet::new();
            for (pred, _) in entries {
                if !predecessors[&block.id].contains(pred) {
                    return Err(LivenessError::InvalidPhiPredecessor {
                        block: block.id,
                        predecessor: *pred,
                    });
                }
                if !seen.insert(*pred) {
                    return Err(LivenessError::DuplicatePhiInput {
                        block: block.id,
                        predecessor: *pred,
                    });
                }
            }
            for pred in &predecessors[&block.id] {
                if !seen.contains(pred) {
                    return Err(LivenessError::MissingPhiInput {
                        block: block.id,
                        predecessor: *pred,
                    });
                }
            }
        }
    }
    // The interpreter reads phi entries; codegen reads RecurJump.args.
    // They must name the same ordered operands for shared root metadata.
    for block in blocks {
        if let Terminator::RecurJump { target, args } = &block.terminator {
            let incoming: Vec<_> = by_id[target]
                .phis
                .iter()
                .map(|phi| {
                    let Inst::Phi(_, entries) = phi else {
                        unreachable!()
                    };
                    entries
                        .iter()
                        .find(|(pred, _)| *pred == block.id)
                        .unwrap()
                        .1
                })
                .collect();
            if incoming != *args {
                return Err(LivenessError::RecurPhiMismatch {
                    from: block.id,
                    to: *target,
                });
            }
        }
    }
    let mut live_in: HashMap<BlockId, LiveSet> =
        blocks.iter().map(|b| (b.id, LiveSet::new())).collect();
    loop {
        let mut changed = false;
        for block in blocks.iter().rev() {
            let out = outgoing(block, &by_id, &live_in);
            let before_phis = block_entry(block, out);
            if live_in[&block.id] != before_phis {
                live_in.insert(block.id, before_phis);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    Ok(Solved { by_id, live_in })
}

/// Derive retirement lists from SSA operand liveness.
pub fn analyze(ir: &IrFunction) -> Result<Liveness, LivenessError> {
    let blocks = &ir.blocks;
    let Solved { by_id, live_in } = solve(blocks)?;
    let mut result = Liveness {
        blocks: HashMap::new(),
        unused_params: Vec::new(),
        local_reads: HashSet::new(),
    };
    collect_local_reads(ir, &mut result.local_reads);
    let mut entry_liveness = HashMap::new();
    let mut edge_liveness = HashMap::new();
    for block in blocks {
        let edges: Vec<_> = successors(&block.terminator)
            .into_iter()
            .map(|to| (to, edge(block.id, by_id[&to], &live_in[&to])))
            .collect();
        let mut live: LiveSet = terminator_uses(&block.terminator).into_iter().collect();
        for (_, edge_live) in &edges {
            live.extend(edge_live);
        }
        edge_liveness.insert(block.id, (edges, live.clone()));

        let mut after_inst = vec![Vec::new(); block.insts.len()];
        for (index, inst) in block.insts.iter().enumerate().rev() {
            // Compare only the destination and operands with the current live
            // set. Cloning the set at each instruction is quadratic for a
            // wide block that accumulates many values before one last use.
            let dst = inst.dst();
            let uses = inst.uses();
            let dead = &mut after_inst[index];
            dead.extend(
                dst.into_iter()
                    .chain(uses.iter().copied())
                    .filter(|v| !live.contains(v)),
            );
            dead.sort_unstable_by_key(|v| v.0);
            dead.dedup();
            if let Some(dst) = dst {
                live.remove(&dst);
            }
            live.extend(uses);
        }
        let dead_phis = block
            .phis
            .iter()
            .filter_map(Inst::dst)
            .filter(|v| !live.contains(v))
            .collect();
        entry_liveness.insert(block.id, live);
        result.blocks.insert(
            block.id,
            BlockLiveness {
                after_inst,
                dead_phis,
                outgoing: HashMap::new(),
            },
        );
    }
    if let Some(first) = blocks.first() {
        result.unused_params = ir
            .params
            .iter()
            .map(|(_, var)| *var)
            .filter(|var| !entry_liveness[&first.id].contains(var))
            .collect();
    }
    for (from, (edges, live_out)) in edge_liveness {
        let outgoing = &mut result.blocks.get_mut(&from).unwrap().outgoing;
        for (to, edge_live) in edges {
            outgoing.insert(
                to,
                EdgeRetirement {
                    before_phis: live_out.difference(&edge_live).copied().collect(),
                    after_phis: edge_live
                        .difference(&entry_liveness[&to])
                        .copied()
                        .collect(),
                },
            );
        }
    }
    Ok(result)
}

fn collect_local_reads(ir: &IrFunction, names: &mut HashSet<Arc<str>>) {
    for inst in ir.blocks.iter().flat_map(|block| &block.insts) {
        if let Inst::LoadLocal(_, name) = inst {
            names.insert(name.clone());
        }
    }
    for sub in &ir.subfunctions {
        collect_local_reads(sub, names);
    }
}

/// Block-entry-only analysis for consumers such as async save sets. Avoids
/// constructing instruction-boundary snapshots and outgoing-edge tables.
pub fn block_entries(blocks: &[Block]) -> Result<HashMap<BlockId, LiveSet>, LivenessError> {
    Ok(solve(blocks)?.live_in)
}

fn edge(from: BlockId, to: &Block, live_in: &LiveSet) -> LiveSet {
    let mut live = live_in.clone();
    for phi in &to.phis {
        let Inst::Phi(_, entries) = phi else {
            unreachable!()
        };
        for (pred, value) in entries {
            if *pred == from {
                live.insert(*value);
            }
        }
    }
    live
}
fn outgoing(
    block: &Block,
    by_id: &HashMap<BlockId, &Block>,
    live_in: &HashMap<BlockId, LiveSet>,
) -> LiveSet {
    let mut live = LiveSet::new();
    for successor in successors(&block.terminator) {
        live.extend(edge(block.id, by_id[&successor], &live_in[&successor]));
    }
    live
}
fn transfer(inst: &Inst, live: &mut LiveSet) {
    if let Some(dst) = inst.dst() {
        live.remove(&dst);
    }
    live.extend(inst.uses());
}
fn remove_phi_defs(block: &Block, live: &mut LiveSet) {
    for phi in &block.phis {
        if let Some(dst) = phi.dst() {
            live.remove(&dst);
        }
    }
}
fn block_entry(block: &Block, mut live: LiveSet) -> LiveSet {
    live.extend(terminator_uses(&block.terminator));
    for inst in block.insts.iter().rev() {
        transfer(inst, &mut live);
    }
    remove_phi_defs(block, &mut live);
    live
}
fn successors(term: &Terminator) -> Vec<BlockId> {
    match term {
        Terminator::Jump(to) | Terminator::RecurJump { target: to, .. } => vec![*to],
        Terminator::Branch {
            then_block,
            else_block,
            ..
        } if then_block == else_block => vec![*then_block],
        Terminator::Branch {
            then_block,
            else_block,
            ..
        } => vec![*then_block, *else_block],
        Terminator::Return(_) | Terminator::Unreachable => vec![],
    }
}
fn terminator_uses(term: &Terminator) -> Vec<VarId> {
    match term {
        Terminator::Return(value) | Terminator::Branch { cond: value, .. } => vec![*value],
        Terminator::RecurJump { args, .. } => args.clone(),
        Terminator::Jump(_) | Terminator::Unreachable => vec![],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Const;

    #[test]
    fn wide_block_retires_operands_at_their_last_use() {
        let mut ir = IrFunction::new(None, None);
        let entry = ir.fresh_block();
        let values: Vec<_> = (0..8000).map(|_| ir.fresh_var()).collect();
        let result = ir.fresh_var();
        let mut insts: Vec<_> = values
            .iter()
            .map(|&v| Inst::Const(v, Const::Long(1)))
            .collect();
        insts.push(Inst::AllocVector(result, values.clone()));
        ir.blocks.push(Block {
            id: entry,
            phis: vec![],
            insts,
            terminator: Terminator::Return(result),
        });
        let retirement = analyze(&ir).unwrap();
        let retirements = &retirement.blocks[&entry].after_inst;
        assert!(retirements[..values.len()].iter().all(Vec::is_empty));
        assert_eq!(retirements[values.len()], values);
    }

    #[test]
    fn dead_results_and_untaken_branch_operands_are_retired() {
        let mut ir = IrFunction::new(None, None);
        let entry = ir.fresh_block();
        let yes = ir.fresh_block();
        let no = ir.fresh_block();
        let cond = ir.fresh_var();
        let left = ir.fresh_var();
        let right = ir.fresh_var();
        let unused = ir.fresh_var();
        ir.blocks.push(Block {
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
        for (id, value) in [(yes, left), (no, right)] {
            ir.blocks.push(Block {
                id,
                phis: vec![],
                insts: vec![],
                terminator: Terminator::Return(value),
            });
        }
        let retirement = analyze(&ir).unwrap();
        let block = &retirement.blocks[&entry];
        assert_eq!(block.after_inst[3], [unused]);
        for (target, discarded) in [(yes, right), (no, left)] {
            let dead = &block.outgoing[&target].before_phis;
            assert_eq!(dead.len(), 2);
            assert!(dead.contains(&cond) && dead.contains(&discarded));
        }
    }
}
