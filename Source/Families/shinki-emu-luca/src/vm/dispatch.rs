//! Result comparisons emitted after a custom selector. Separate true
//! destinations from statistics updates and jumps back to the selector.
use super::state::{fixed_body, split_expression};
use crate::script::{Script, opcode::Sem, profile::ScriptProfile};

fn ungroup(mut s: &str) -> Option<&str> {
    s = s.trim();
    while s.starts_with('(') {
        let mut depth = 0usize;
        let mut close = None;
        for (at, c) in s.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        close = Some(at);
                        break;
                    }
                }
                _ => {}
            }
        }
        if close? + 1 != s.len() {
            break;
        }
        s = s.get(1..s.len() - 1)?.trim();
    }
    Some(s)
}

fn equality(test: &[u8], variable: u16) -> Option<i32> {
    let (lhs, rhs) = ungroup(std::str::from_utf8(test).ok()?)?.split_once("==")?;
    let var = ungroup(lhs)?.strip_prefix('#')?.parse::<u16>().ok()?;
    (var == variable).then_some(())?;
    ungroup(rhs)?.parse().ok()
}

pub(super) fn destinations(
    script: &Script,
    profile: &ScriptProfile,
    start: usize,
    variable: u16,
) -> Vec<i32> {
    let rows = script.instructions();
    let mut choices = Vec::new();
    for (index, op) in rows.iter().enumerate().skip(start.saturating_add(1)) {
        match profile.semantic(op.opcode) {
            Some(Sem::Task | Sem::End | Sem::Farrreturn | Sem::Return) => break,
            Some(Sem::Ifn) => {}
            _ => continue,
        }
        let Ok(Some((test, rest))) = fixed_body(op).and_then(split_expression) else {
            continue;
        };
        let Some(value) = equality(test, variable) else {
            continue;
        };
        let Ok(raw) = <[u8; 4]>::try_from(rest) else {
            continue;
        };
        let Some(end) = script.instruction_at(u32::from_le_bytes(raw) as usize) else {
            continue;
        };
        let Some(branch) = rows.get(index + 1..end) else {
            continue;
        };
        let calls = branch
            .iter()
            .take_while(|candidate| {
                !matches!(
                    profile.semantic(candidate.opcode),
                    Some(Sem::Task | Sem::Return | Sem::Farrreturn | Sem::End)
                )
            })
            .any(|candidate| {
                matches!(
                    profile.semantic(candidate.opcode),
                    Some(Sem::Gosub | Sem::Farcall | Sem::Jump)
                )
            });
        if calls && !choices.contains(&value) {
            choices.push(value);
        }
    }
    choices
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparison_must_be_only_the_task_result() {
        assert_eq!(equality(b"((#36)==1)", 36), Some(1));
        assert_eq!(equality(b" ( #36 == (8) ) ", 36), Some(8));
        assert_eq!(equality(b"(#36==0)", 3), None);
        assert_eq!(equality(b"(#36==1 && #7)", 36), None);
        assert_eq!(equality(b"(#36)==(1)+3", 36), None);
        assert_eq!(equality(b"(#36!=99)", 36), None);
    }
}
