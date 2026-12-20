//! Conditional inline markup `[(expression),body]`.
//!
//! The reference scripts place tags of this form at the head of some choice
//! strings: the expression is evaluated against the VM state and the choice is
//! only offered when it is non-zero. The body after the comma is empty in the
//! recorded choices; the tag itself renders nothing. The same grammar is
//! accepted inside ordinary text, where the body is kept when the condition
//! holds and dropped otherwise.
//!
//! An expression that calls an engine symbol or function this layer does not
//! model cannot be evaluated. Such conditions fail open (the tag is treated as
//! true) so content is never hidden because of a missing engine service.

use crate::vm::state::State;

/// Character-index bounds of one `[(expression),body]` tag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TagBounds {
    /// First character of the expression, just after `[(`.
    pub expression_start: usize,
    /// The closing `)` of the expression.
    pub expression_end: usize,
    /// First character of the body, just after `),`.
    pub body_start: usize,
    /// The closing `]` of the body.
    pub body_end: usize,
    /// First character after the whole tag.
    pub end: usize,
}

/// Locate a conditional tag starting at `at`, which must point at `[`.
///
/// Parentheses inside the expression are matched with nesting so an expression
/// such as `[((#a==1)&&(#b==2)),]` is read as one tag.
pub(crate) fn tag_at(chars: &[char], at: usize) -> Option<TagBounds> {
    if chars.get(at) != Some(&'[') || chars.get(at + 1) != Some(&'(') {
        return None;
    }
    let expression_start = at + 2;
    let mut depth = 1usize;
    let mut cursor = expression_start;
    while cursor < chars.len() {
        match chars[cursor] {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        cursor += 1;
    }
    if depth != 0 {
        return None;
    }
    let expression_end = cursor;
    if chars.get(expression_end + 1) != Some(&',') {
        return None;
    }
    let body_start = expression_end + 2;
    let mut body_end = body_start;
    while body_end < chars.len() && chars[body_end] != ']' {
        body_end += 1;
    }
    if body_end >= chars.len() {
        return None;
    }
    Some(TagBounds {
        expression_start,
        expression_end,
        body_start,
        body_end,
        end: body_end + 1,
    })
}

/// Evaluate one condition expression against the VM state.
///
/// Unresolved expressions (engine symbols or functions) and malformed
/// expressions are treated as true so the caller does not hide content.
pub fn evaluate_condition(expression: &str, state: &State) -> bool {
    match state.evaluate(expression.trim().as_bytes()) {
        Ok(Some(value)) => value != 0,
        Ok(None) | Err(_) => true,
    }
}

/// Expand every conditional tag in `raw` using `condition` to evaluate it.
pub fn expand_with(raw: &str, mut condition: impl FnMut(&str) -> bool) -> String {
    let chars: Vec<char> = raw.chars().collect();
    expand_chars(&chars, &mut condition)
}

fn expand_chars(chars: &[char], condition: &mut impl FnMut(&str) -> bool) -> String {
    let mut out = String::with_capacity(chars.len());
    let mut at = 0usize;
    while at < chars.len() {
        if let Some(tag) = tag_at(chars, at) {
            let expression: String = chars[tag.expression_start..tag.expression_end]
                .iter()
                .collect();
            if condition(&expression) {
                out.extend(&chars[tag.body_start..tag.body_end]);
            }
            at = tag.end;
        } else {
            out.push(chars[at]);
            at += 1;
        }
    }
    out
}

/// Expand every conditional tag in `raw` against the VM state.
pub fn expand_conditions(raw: &str, state: &State) -> String {
    expand_with(raw, |expression| evaluate_condition(expression, state))
}

/// Resolve one `$d`-separated choice string.
///
/// Leading condition tags with an empty body are visibility guards: the
/// choice is dropped when any guard is false and the tags are otherwise
/// removed from the returned label. Other conditional tags in the label are
/// expanded against `state`. Returns `None` when the choice is hidden.
pub fn resolve_choice(raw: &str, state: &State) -> Option<String> {
    resolve_choice_with(raw, |expression| evaluate_condition(expression, state))
}

/// Resolve one choice string with an explicit condition evaluator.
pub fn resolve_choice_with(
    raw: &str,
    mut condition: impl FnMut(&str) -> bool,
) -> Option<String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut at = 0usize;
    while let Some(tag) = tag_at(&chars, at) {
        if tag.body_start != tag.body_end {
            break;
        }
        let expression: String = chars[tag.expression_start..tag.expression_end]
            .iter()
            .collect();
        if !condition(&expression) {
            return None;
        }
        at = tag.end;
    }
    Some(expand_chars(&chars[at..], &mut condition))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn condition_tags_read_nested_expressions() {
        let mut state = State::default();
        state.set_int(24006, 3);
        let text = "[(#24006>=3),]label";
        assert_eq!(resolve_choice(text, &state).as_deref(), Some("label"));
        state.set_int(24006, 2);
        assert_eq!(resolve_choice(text, &state), None);

        let chars: Vec<char> = "[((#a==1)&&(#b==2)),]".chars().collect();
        let tag = tag_at(&chars, 0).expect("nested parentheses stay one tag");
        let expression: String = chars[tag.expression_start..tag.expression_end]
            .iter()
            .collect();
        assert_eq!(expression, "(#a==1)&&(#b==2)");
    }

    #[test]
    fn unresolved_engine_symbols_fail_open() {
        let state = State::default();
        let text = "[(@is_RB_example),]option";
        assert_eq!(resolve_choice(text, &state).as_deref(), Some("option"));
        assert_eq!(
            expand_conditions("a[(@is_RB_example),b]c", &state),
            "abc"
        );
    }

    #[test]
    fn inline_bodies_follow_the_condition() {
        let mut state = State::default();
        state.set_int(126, 1);
        assert_eq!(
            expand_conditions("[[(#126),ok]]", &state),
            "[ok]",
            "only the tag spelling is consumed"
        );
        state.set_int(126, 0);
        assert_eq!(expand_conditions("[[(#126),ok]]", &state), "[]");
        assert_eq!(
            expand_conditions("[(#126),]plain", &state),
            "plain",
            "an empty body renders nothing and leaves following text intact"
        );
        assert_eq!(
            expand_conditions("[(#126),unclosed", &state),
            "[(#126),unclosed",
            "an unclosed tag stays literal"
        );
    }
}
