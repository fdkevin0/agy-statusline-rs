//! Responsive width measurement, spacer group splitting, and staged compaction.

use std::cmp::Reverse;

use crate::sys::fmt::truncate_to_width;

use super::emit::StyleGeometry;
use super::{CompactStage, Segment};

fn groups_visible_width(groups: &[Vec<Segment>], geom: StyleGeometry) -> usize {
    let sum: usize = groups.iter().map(|g| geom.slice_visible_width(g)).sum();
    sum + groups.len().saturating_sub(1)
}

pub(super) fn split_into_groups(segs: Vec<Segment>) -> Vec<Vec<Segment>> {
    let mut groups: Vec<Vec<Segment>> = Vec::new();
    let mut cur = Vec::new();
    for seg in segs {
        if seg.is_spacer {
            if !cur.is_empty() {
                groups.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(seg);
        }
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    while groups.len() > 3 {
        let tail = groups.remove(3);
        groups[2].extend(tail);
    }
    groups
}

pub(super) fn fit_row_groups(
    mut groups: Vec<Vec<Segment>>,
    max_width: Option<usize>,
    geom: StyleGeometry,
    ellipsis: &str,
) -> Vec<Vec<Segment>> {
    let Some(limit) = max_width.filter(|&w| w > 0) else {
        return groups;
    };
    if groups_visible_width(&groups, geom) <= limit {
        return groups;
    }

    // Apply structured per-segment compaction fallbacks in priority order.
    for &stage in CompactStage::ALL {
        for seg in groups.iter_mut().flatten() {
            seg.apply_compaction(stage);
        }
        if groups_visible_width(&groups, geom) <= limit {
            return groups;
        }
    }

    // Priority-based widget drop (breaking ties right-to-left) and final single-segment truncation.
    while groups_visible_width(&groups, geom) > limit
        && groups.iter().map(Vec::len).sum::<usize>() > 1
    {
        let Some((gi, si)) = groups
            .iter()
            .enumerate()
            .flat_map(|(gi, g)| {
                g.iter()
                    .enumerate()
                    .map(move |(si, s)| (gi, si, s.widget.priority()))
            })
            .min_by_key(|&(gi, si, p)| (p, Reverse((gi, si))))
            .map(|(gi, si, _)| (gi, si))
        else {
            break;
        };
        groups[gi].remove(si);
        if groups[gi].is_empty() {
            groups.remove(gi);
        }
    }

    if groups_visible_width(&groups, geom) > limit && groups.len() == 1 && groups[0].len() == 1 {
        let budget = limit.saturating_sub(geom.pad_per_seg + geom.slice_trail_w);
        if budget == 0 {
            groups.clear();
        } else {
            groups[0][0].text = truncate_to_width(&groups[0][0].text, budget, ellipsis);
        }
    }

    groups
}
