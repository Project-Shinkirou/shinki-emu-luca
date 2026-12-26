//! Ordered progress rules select a menu row. A story entry only sets an
//! input variable. Branching and all subsequent progress writes belong to
//! the boot script, including interludes and restart transitions.
use super::StartupModel;
use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Rule {
    pub row: usize,
    pub equals: Option<(u16, i32)>,
    #[serde(default)]
    pub minimum: usize,
    #[serde(default)]
    pub single: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct Pages {
    pub pitch: u16,
    pub variable: u16,
    pub entry: BTreeMap<String, i32>,
    pub rows: Vec<Vec<String>>,
    pub rules: Vec<Rule>,
    pub extra: usize,
    pub arrows: [u16; 3],
}

impl Pages {
    pub(super) fn valid(&self, start: Option<&StartupModel>) -> bool {
        let Some(start) = start else { return false };
        let Some((_, flags)) = start.completion_counter.split_first() else {
            return false;
        };
        !flags.is_empty()
            && self.variable != 0
            && (1..=512).contains(&self.pitch)
            && (2..=32).contains(&self.rows.len())
            && self.extra < self.rows.len()
            && self
                .rows
                .iter()
                .all(|row| !row.is_empty() && row.len() <= 32 && row.iter().all(|s| !s.is_empty()))
            && self
                .rules
                .last()
                .is_some_and(|r| r.equals.is_none() && r.minimum == 0)
            && self
                .rules
                .iter()
                .all(|r| r.row < self.rows.len() && r.row != self.extra && r.minimum <= flags.len())
            && self
                .entry
                .keys()
                .all(|s| self.rows.iter().any(|v| v.contains(s)))
    }

    pub(crate) fn choose(
        &self,
        start: &StartupModel,
        globals: &BTreeMap<u16, i32>,
    ) -> Option<&Rule> {
        let read = |id: &u16| globals.get(id).copied().unwrap_or(0);
        let (_, flags) = start.completion_counter.split_first()?;
        let completed = flags.iter().filter(|id| read(id) != 0).count();
        self.rules
            .iter()
            .find(|r| r.minimum <= completed && r.equals.is_none_or(|(id, v)| read(&id) == v))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn one_shot_and_end_pages_use_shared_progress_only() {
        let mut globals = BTreeMap::new();
        let start = StartupModel {
            completion_counter: vec![42, 51, 52],
            ..Default::default()
        };
        let m: Pages = serde_json::from_str(
            r#"{
            "entry":{"Story":3},"variable":19,"pitch":26,"arrows":[10,300,60],
            "rows":[["Start"],["Story"],["Start","Story"],["Gallery"],["Start"]],
            "extra":3,"rules":[{"row":2,"equals":[60,1]},{"row":1,"minimum":2},
            {"row":4,"equals":[71,1],"single":true},{"row":0}]
        }"#,
        )
        .unwrap();
        assert!(m.valid(Some(&start)));
        for (id, value, row, single) in [
            (42, 9, 0, false),
            (51, 1, 0, false),
            (71, 1, 4, true),
            (71, 2, 0, false),
            (51, 1, 0, false),
            (52, 1, 1, false),
            (60, 1, 2, false),
        ] {
            globals.insert(id, value);
            let rule = m.choose(&start, &globals).unwrap();
            assert_eq!((rule.row, rule.single), (row, single));
        }
    }
}
