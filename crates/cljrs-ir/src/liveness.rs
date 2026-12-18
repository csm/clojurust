//! SSA live-variable analysis for IR register retirement.
//!
//! Phi operands are live on their predecessor edge, not in the phi destination
//! block. This keeps loop initial values out of back-edge save sets and gives
//! the interpreter exact sets for clearing obsolete registers.

use std::collections::{HashMap, HashSet};

use crate::{Block, BlockId, Inst, Terminator, VarId};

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
    pub boundaries: Vec<LiveSet>,
}

#[derive(Debug, Clone)]
pub struct Liveness {
    pub blocks: HashMap<BlockId, BlockLiveness>,
    pub edges: HashMap<(BlockId, BlockId), LiveSet>,
}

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

        let mut live_after = live_out.clone();
        for var in terminator_uses(&block.terminator) {
            live_after.vars.insert(var);
        }
        let mut boundaries = vec![LiveSet::default(); block.insts.len() + 1];
        for (index, inst) in block.insts.iter().enumerate().rev() {
            boundaries[index + 1] = live_after.clone();
            if let Some(dst) = inst.dst() {
                live_after.vars.remove(&dst);
            }
            live_after.vars.extend(inst.uses());
        }
        boundaries[0] = live_after.clone();

        blocks_out.insert(
            block.id,
            BlockLiveness {
                live_in: live_in.get(&block.id).cloned().unwrap_or_default(),
                live_out,
                boundaries,
            },
        );
    }

    Ok(Liveness {
        blocks: blocks_out,
        edges,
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
        assert_eq!(block.boundaries.len(), 4);
        assert!(block.boundaries[0].is_empty());
        assert!(block.boundaries[1].contains(v1));
        assert!(block.boundaries[2].contains(v1));
        assert!(block.boundaries[2].contains(v2));
        assert!(block.boundaries[3].contains(v3));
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

        let liveness = analyze(&f.blocks).unwrap();
        let entry_edge = &liveness.edges[&(entry, header)];
        let back_edge = &liveness.edges[&(header, header)];
        assert!(entry_edge.contains(initial));
        assert!(!entry_edge.contains(next));
        assert!(back_edge.contains(next));
        assert!(!back_edge.contains(initial));
    }
}
