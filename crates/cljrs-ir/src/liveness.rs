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
    pub after_phis: LiveSet,
    /// Live registers after each instruction selected by the caller.
    pub after_inst: HashMap<usize, LiveSet>,
    /// Registers needed on a recur edge, including the successor's phi inputs.
    pub recur_edge: Option<LiveSet>,
}

#[derive(Debug, Clone)]
pub struct Liveness {
    pub blocks: HashMap<BlockId, BlockLiveness>,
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

/// Analyze operand lifetimes at block entries, recur edges, and after the
/// instructions selected by `save_after`.
pub fn analyze(
    ir: &IrFunction,
    save_after: impl Fn(&Inst) -> bool,
) -> Result<Liveness, LivenessError> {
    let blocks = &ir.blocks;
    let Solved { by_id, live_in } = solve(blocks)?;
    let mut result = Liveness {
        blocks: HashMap::new(),
        local_reads: HashSet::new(),
    };
    collect_local_reads(ir, &mut result.local_reads);
    for block in blocks {
        let mut live = outgoing(block, &by_id, &live_in);
        let recur_edge =
            matches!(block.terminator, Terminator::RecurJump { .. }).then(|| live.clone());
        live.extend(terminator_uses(&block.terminator));
        let mut after_inst = HashMap::new();
        for (index, inst) in block.insts.iter().enumerate().rev() {
            if save_after(inst) {
                after_inst.insert(index, live.clone());
            }
            transfer(inst, &mut live);
        }
        result.blocks.insert(
            block.id,
            BlockLiveness {
                after_phis: live,
                after_inst,
                recur_edge,
            },
        );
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
