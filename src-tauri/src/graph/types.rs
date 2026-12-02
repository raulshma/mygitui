//! Commit-graph lane layout contract.
//!
//! CONTRACT: pure functions, no git2 dependency — unit-testable on generated
//! DAGs. The layout consumes `CommitInfo` pages in walk order and produces
//! render-ready rows for the canvas graph.
//!
//! Algorithm (classic lane assignment, git-graph style):
//!
//! * Input is topological walk order (children before parents, newest first).
//! * A commit whose sha already occupies a lane (placed there by an earlier
//!   child) renders in that lane; otherwise it takes the lowest free lane
//!   (`next_free` strategy: reuse freed slots first, extend only when full).
//! * The first parent continues in the commit's own lane unless that parent
//!   was already assigned elsewhere by another child, in which case the lane
//!   bends (edge lane -> parent lane) and the commit's lane is freed. When
//!   that earlier claim sits in a lane to the RIGHT of the commit's lane
//!   (a merged branch that rendered before the merge), the claim is
//!   re-homed onto the commit's lane instead and the side line bends in —
//!   git's leftmost-wins column mapping keeps the mainline straight.
//! * Additional parents reuse an existing lane assignment for their sha or
//!   open the lowest free lane not used as a bend source on this row; this
//!   keeps the row's independent parent edges from crossing.
//! * Every lane that was already open before a row and remains open after it
//!   carries its own outgoing edge into the next row, unless a row edge already
//!   leaves that lane. A convergence edge into the lane does not replace this
//!   continuation. Newly opened parent lanes are carried by the edge that
//!   opens them.
//! * A root commit (no parents) frees its lane. Lane indices are never
//!   reassigned (no compaction), so layout is page-boundary independent:
//!   feeding the same commits through any page split with a shared
//!   `LaneState` yields byte-identical rows.

use std::collections::HashMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use ts_rs::TS;

/// Connection from one row to the row below (or within-row bends).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct GraphEdge {
    pub from: u16,
    pub to: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[ts(export)]
pub struct GraphRow {
    pub sha: String,
    /// Lane index of this commit's node.
    pub lane: u16,
    /// Edges drawn from this row to the next page row.
    pub edges: Vec<GraphEdge>,
    /// Total lanes in use at this row (for column sizing).
    pub lane_count: u16,
}

/// Incremental layout state carried between pages.
#[derive(Debug, Default)]
pub struct LaneState {
    /// sha -> lane assignment for active (unmerged) branches. The Vec is
    /// the ordering authority (lane indices); `lane_index` mirrors it
    /// (sha → lane) so `lane_of` is O(1) instead of a linear scan with a
    /// string compare per commit/parent on wide graphs. Sharing `Arc<str>`
    /// between both structures avoids duplicating every 40-byte SHA on
    /// `set_lane`.
    pub lanes: Vec<Option<Arc<str>>>,
    /// Mirror of `lanes`: sha → lane index. Kept in sync by [`Self::set_lane`]
    /// and [`Self::rehome_lane`].
    lane_index: HashMap<Arc<str>, u16>,
    pub next_free: u16,
}

impl LaneState {
    /// Lane currently holding `sha`, if any.
    fn lane_of(&self, sha: &str) -> Option<u16> {
        self.lane_index.get(sha).copied()
    }

    /// Write one lane's occupancy, keeping the sha→lane mirror in sync.
    /// Each sha occupies at most one lane (a parent is only placed when
    /// `lane_of` misses it), so clearing a slot always targets the map's
    /// only entry for that sha.
    fn set_lane(&mut self, lane: u16, sha: Option<&str>) {
        let index = usize::from(lane);
        if let Some(old) = self.lanes[index].take() {
            if self.lane_index.get(&old).copied() == Some(lane) {
                self.lane_index.remove(&old);
            }
        }
        if let Some(sha) = sha {
            let shared: Arc<str> = Arc::from(sha);
            self.lanes[index] = Some(Arc::clone(&shared));
            self.lane_index.insert(shared, lane);
        }
    }

    /// Move an existing sha claim from `from` to `to` without reallocating
    /// its shared `Arc<str>`.
    fn rehome_lane(&mut self, from: u16, to: u16) {
        let from_idx = usize::from(from);
        let to_idx = usize::from(to);
        if let Some(old_to) = self.lanes[to_idx].take() {
            if self.lane_index.get(&old_to).copied() == Some(to) {
                self.lane_index.remove(&old_to);
            }
        }
        if let Some(shared) = self.lanes[from_idx].take() {
            if let Some(slot) = self.lane_index.get_mut(&shared) {
                *slot = to;
            } else {
                self.lane_index.insert(Arc::clone(&shared), to);
            }
            self.lanes[to_idx] = Some(shared);
        }
    }

    /// Lowest free lane; reuses freed slots first, extends only when every
    /// allocated lane is occupied. `next_free` tracks the never-used high-water
    /// mark so the vector never exceeds the peak graph width.
    fn allocate_lane(&mut self) -> u16 {
        self.allocate_lane_excluding(None)
    }

    /// Lowest free lane, excluding a bend source on the current row. That
    /// lane is empty in the next-row state, but reusing it for a different
    /// parent would make the row's edges cross.
    fn allocate_lane_excluding(&mut self, reserved: Option<u16>) -> u16 {
        if let Some(i) = self
            .lanes
            .iter()
            .enumerate()
            .position(|(i, slot)| slot.is_none() && reserved != Some(i as u16))
        {
            return i as u16;
        }
        let i = usize::from(self.next_free).max(self.lanes.len());
        self.next_free = i as u16 + 1;
        self.lanes.push(None);
        i as u16
    }
}

/// Lay out one page of commits (walk order, topo-sorted upstream).
/// Mutates `state` so the next page continues seamlessly.
pub fn layout_page(
    commits: &[crate::engine::types::CommitInfo],
    state: &mut LaneState,
) -> Vec<GraphRow> {
    let mut rows = Vec::with_capacity(commits.len());
    // Reused per row: the open-lane bitmap changes size with the graph width,
    // but allocating a fresh Vec for every commit is avoidable.
    let mut open_before: Vec<bool> = Vec::new();
    // Per-row bitmap of lanes an edge leaves from: O(1) membership tests for
    // the pass-through loop below (the previous `edges.iter().any` scan made
    // the row O(width * edges)).
    let mut edge_sources: Vec<bool> = Vec::new();

    for commit in commits {
        // Existing lines may converge with a parent edge on this row, but
        // still need their own outgoing segment to reach that parent.
        open_before.clear();
        let mut open_before_count = 0usize;
        for slot in &state.lanes {
            let is_open = slot.is_some();
            if is_open {
                open_before_count += 1;
            }
            open_before.push(is_open);
        }

        // 1. Resolve this commit's lane: an earlier child may have placed it.
        let lane = match state.lane_of(&commit.sha) {
            Some(lane) => lane,
            None => state.allocate_lane(),
        };
        // The commit is consumed; its slot is free until a parent reclaims it.
        state.set_lane(lane, None);

        // 2. Wire parents, collecting edges from this row to the parent
        //    nodes. First-parent special case: when the first parent was
        //    already claimed by an earlier child in a lane to the RIGHT of
        //    ours (a merged branch that rendered before the merge), our
        //    mainline lane wins — the earlier claim bends in over this row
        //    (git's leftmost-wins column mapping). Without this the
        //    mainline would step into the side lane and stay there.
        let mut edges: Vec<GraphEdge> =
            Vec::with_capacity(open_before_count + commit.parents.len() + 1);
        let mut reserved_bend_source: Option<u16> = None;
        for (idx, parent) in commit.parents.iter().enumerate() {
            let to = match state.lane_of(parent) {
                Some(existing) => {
                    if idx == 0 && existing > lane {
                        // Re-home the first parent onto our lane; the side
                        // line that claimed it bends in below this row. Keep
                        // its source lane clear for this row so another
                        // parent edge cannot cross the bend.
                        state.rehome_lane(existing, lane);
                        reserved_bend_source = Some(existing);
                        edges.push(GraphEdge {
                            from: existing,
                            to: lane,
                        });
                        lane
                    } else {
                        // Convergence: another child already placed this
                        // parent (at our lane or to its left).
                        existing
                    }
                }
                None => {
                    if idx == 0 {
                        // First parent continues in the commit's own lane.
                        state.set_lane(lane, Some(parent.as_str()));
                        lane
                    } else {
                        let opened = state.allocate_lane_excluding(reserved_bend_source);
                        state.set_lane(opened, Some(parent.as_str()));
                        opened
                    }
                }
            };
            edges.push(GraphEdge { from: lane, to });
        }

        // Pass-through lanes: lines that were open before this row continue
        // unless an edge explicitly leaves their lane. An incoming edge to
        // that lane brings another line in; it does not carry the existing
        // line onward to the same parent. Track `highest_open` during the same
        // scan instead of walking `state.lanes` a second time.
        edge_sources.clear();
        edge_sources.resize(state.lanes.len(), false);
        for edge in &edges {
            if let Some(source) = edge_sources.get_mut(usize::from(edge.from)) {
                *source = true;
            }
        }
        let mut highest_open: Option<u16> = None;
        for (m, slot) in state.lanes.iter().enumerate() {
            if slot.is_some() {
                let m_u16 = m as u16;
                highest_open = Some(m_u16);
                if open_before.get(m).copied().unwrap_or(false) && !edge_sources[m] {
                    edges.push(GraphEdge {
                        from: m_u16,
                        to: m_u16,
                    });
                }
            }
        }
        edges.sort_unstable();
        edges.dedup();

        // 3. Column sizing: the node lane, every lane still open below this
        //    row (parents and pass-throughs), and every lane an edge of
        //    this row touches (bend sources included).
        let mut width = usize::from(lane) + 1;
        if let Some(open) = highest_open {
            width = width.max(usize::from(open) + 1);
        }
        for edge in &edges {
            width = width
                .max(usize::from(edge.from) + 1)
                .max(usize::from(edge.to) + 1);
        }
        let lane_count = width as u16;
        rows.push(GraphRow {
            sha: commit.sha.clone(),
            lane,
            edges,
            lane_count,
        });
    }

    rows
}

#[cfg(test)]
mod unit_tests {
    use super::*;
    use crate::engine::types::{CommitInfo, GitSignature};

    fn commit(sha: &str, parents: &[&str]) -> CommitInfo {
        CommitInfo {
            sha: sha.to_owned(),
            parents: parents.iter().map(|p| (*p).to_owned()).collect(),
            author: GitSignature {
                name: "test".to_owned(),
                email: "test@example.com".to_owned(),
                time: 0,
                offset_minutes: 0,
            },
            committer: GitSignature {
                name: "test".to_owned(),
                email: "test@example.com".to_owned(),
                time: 0,
                offset_minutes: 0,
            },
            summary: sha.to_owned(),
            refs: Vec::new(),
        }
    }

    #[test]
    fn rehome_and_bend_source_exclusion_preserve_non_crossing_layout() {
        // Side branch tip `S` claims parent `P` on lane 1, while lane 0 is
        // occupied by `M` (which merges `P` as first parent and `X` as second).
        // When `M` renders on lane 0, `P` re-homes from lane 1 to lane 0, lane 1
        // is reserved as the bend source so `X` must open lane 2 rather than
        // crossing the 1 -> 0 bend.
        let commits = vec![
            commit("head", &["M"]),
            commit("S", &["P"]),
            commit("M", &["P", "X"]),
        ];
        let mut state = LaneState::default();
        let rows = layout_page(&commits, &mut state);

        assert_eq!(rows[2].sha, "M");
        assert_eq!(rows[2].lane, 0);
        assert_eq!(
            rows[2].edges,
            vec![
                GraphEdge { from: 0, to: 0 },
                GraphEdge { from: 0, to: 2 },
                GraphEdge { from: 1, to: 0 },
            ]
        );
        assert_eq!(rows[2].lane_count, 3);
        assert_eq!(state.lane_of("P"), Some(0));
        assert_eq!(state.lane_of("X"), Some(2));
        assert!(state.lanes[1].is_none());
    }

    #[test]
    fn lane_state_mirror_stays_synced_across_set_clear_and_rehome() {
        let mut state = LaneState::default();
        let l0 = state.allocate_lane();
        state.set_lane(l0, Some("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
        let l1 = state.allocate_lane();
        assert_eq!((l0, l1), (0, 1));

        state.set_lane(l0, None);
        state.set_lane(l1, Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert_eq!(
            state.lane_of("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            Some(1)
        );
        state.rehome_lane(l1, l0);
        assert_eq!(
            state.lane_of("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            Some(0)
        );
        assert!(state.lanes[1].is_none());
        assert_eq!(
            state.lanes[0].as_deref(),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );

        state.set_lane(l0, None);
        assert_eq!(
            state.lane_of("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
            None
        );
        assert!(state.lanes[0].is_none());
    }
}
