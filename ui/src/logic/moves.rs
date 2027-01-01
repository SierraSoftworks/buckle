//! What changed on the server, as `GET /changes` answers it: which page each
//! answer concerns, and what the Overview takes from it as it is.

use std::collections::VecDeque;
use std::rc::Rc;

use buckle_api::{Changes, Gone, LiveEvent, Overview, TargetKind};

use super::units::stack_target;

/// What a page shows, to tell whether a change is its to fetch again for.
#[derive(Debug, Clone, PartialEq)]
pub enum Shows {
    Everything,
    /// A target with its units.
    Target(String),
    /// A unit, by its path, on all of its targets.
    Unit(String),
}

impl Shows {
    fn placement(&self, target: &str, unit: &str) -> bool {
        match self {
            Shows::Everything => true,
            Shows::Target(id) => id == target,
            Shows::Unit(path) => path == unit,
        }
    }

    fn target(&self, target: &str) -> bool {
        match self {
            Shows::Everything => true,
            Shows::Target(id) => id == target,
            // A unit's own record, where it has one.
            Shows::Unit(path) => path
                .strip_prefix("terraform/")
                .is_some_and(|name| target == stack_target(name)),
        }
    }

    /// Whether what it shows is among `changes`.
    pub fn any_of(&self, changes: &Changes) -> bool {
        changes.reset
            || changes
                .placements
                .iter()
                .any(|p| self.placement(&p.target, &p.unit))
            || changes.targets.iter().any(|t| self.target(&t.id))
            || changes.gone.iter().any(|gone| match gone {
                Gone::Placement { target, unit } => self.placement(target, unit),
                Gone::Target { id } => self.target(id),
                Gone::Rollout { .. } => false,
            })
    }
}

/// The answers received, each numbered. A fetch notes the newest number as it
/// begins: what comes after may be news to it, and what came before cannot be.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Moves {
    pub seq: u64,
    entries: VecDeque<(u64, Rc<Changes>)>,
}

impl Moves {
    pub const CAPACITY: usize = 32;

    pub fn push(&mut self, changes: Changes) {
        self.seq += 1;
        self.entries.push_back((self.seq, Rc::new(changes)));
        while self.entries.len() > Self::CAPACITY {
            self.entries.pop_front();
        }
    }

    /// Those after `seq`, oldest first.
    pub fn since(&self, seq: u64) -> impl Iterator<Item = &Rc<Changes>> + '_ {
        self.entries
            .iter()
            .filter(move |(s, _)| *s > seq)
            .map(|(_, c)| c)
    }

    /// The newest after `seq` that `wanted` takes; where some are held no
    /// more, the newest there is.
    pub fn newest(&self, seq: u64, wanted: impl Fn(&Changes) -> bool) -> Option<u64> {
        let oldest = self.entries.front().map_or(self.seq + 1, |(s, _)| *s);
        if seq + 1 < oldest {
            return Some(self.seq);
        }
        let mut found = self.entries.iter().rev().take_while(|(s, _)| *s > seq);
        found.find(|(_, c)| wanted(c)).map(|(s, _)| *s)
    }
}

/// Whether the server should be asked what changed, once `event` arrived.
pub fn moves(event: &LiveEvent) -> bool {
    match event {
        LiveEvent::HostChanged { .. }
        | LiveEvent::StackChanged { .. }
        | LiveEvent::RolloutChanged { .. }
        | LiveEvent::RolloutHostChanged { .. } => true,
        LiveEvent::RunProgress { progress } => progress.module_state.is_some(),
        _ => super::pause::changes_units(event),
    }
}

/// Whether the Overview has to load again for `changes`: the rest it takes
/// as it comes, or from the events.
pub fn overview_reloads(changes: &Changes) -> bool {
    changes.reset
        || changes
            .gone
            .iter()
            .any(|g| matches!(g, Gone::Target { .. }))
}

/// Brings the Overview's totals and Terraform units up to date. Its hosts,
/// clusters and rollout follow the events.
pub fn apply_moves(overview: &mut Overview, changes: &Changes) {
    if let Some(counts) = &changes.unit_counts {
        overview.units = counts.clone();
    }
    if let Some(counts) = &changes.target_counts {
        overview.targets = counts.clone();
    }
    for unit in changes
        .targets
        .iter()
        .filter(|t| t.kind == TargetKind::Stack)
    {
        match overview.fleet.stacks.iter_mut().find(|s| s.id == unit.id) {
            Some(held) => *held = unit.clone(),
            None => overview.fleet.stacks.push(unit.clone()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on(target: &str, unit: &str) -> Changes {
        let gone = Gone::Placement {
            target: target.into(),
            unit: unit.into(),
        };
        Changes {
            gone: vec![gone],
            ..Default::default()
        }
    }

    #[test]
    fn a_page_loads_again_only_for_what_it_shows() {
        let reset = Changes {
            reset: true,
            ..Default::default()
        };
        for (shows, concerned) in [
            (Shows::Everything, true),
            (Shows::Target("home".into()), true),
            (Shows::Unit("nomad/web".into()), true),
            (Shows::Target("lab".into()), false),
            (Shows::Unit("host/web".into()), false),
        ] {
            let said = shows.any_of(&on("home", "nomad/web"));
            assert_eq!(said, concerned, "{shows:?}");
            assert!(shows.any_of(&reset), "{shows:?}");
            assert!(!shows.any_of(&Changes::default()), "{shows:?}");
        }
    }

    #[test]
    fn only_answers_that_came_after_a_fetch_began_are_news_to_it() {
        let mut moves = Moves::default();
        moves.push(on("home", "nomad/web"));
        let began = moves.seq;
        let web = |c: &Changes| Shows::Unit("nomad/web".into()).any_of(c);
        assert_eq!(moves.newest(began, web), None);
        moves.push(on("home", "nomad/other"));
        assert_eq!(moves.newest(began, web), None);
        moves.push(on("home", "nomad/web"));
        assert_eq!(moves.newest(began, web), Some(3));
        // With some of them dropped, any of those may have been.
        for _ in 0..Moves::CAPACITY {
            moves.push(on("home", "nomad/other"));
        }
        assert_eq!(moves.newest(began, web), Some(moves.seq));
    }
}
