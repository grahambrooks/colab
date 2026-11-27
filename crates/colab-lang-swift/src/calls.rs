//! Rewrite Swift call expressions using a template.
//!
//! A `call_expression`'s `function` field is the callee, a
//! `simple_identifier` (`oldFn(a)`) or a `navigation_expression`
//! (`Old.run(a)`), taken verbatim, so `Old.run` and `run` are distinct
//! targets. A subscript (`list[0]`) is a `subscript_expression`, never a
//! call.
//!
//! Arguments are the `arguments` field, trailing closures `closure` fields.
//! **Calls with only a trailing closure are skipped** — they have no
//! `arguments`, and a template cannot express a closure body.
//!
//! Argument labels are part of the argument text, so `$1` for
//! `f(name: x)` expands to `name: x`. Reordering labelled arguments with
//! positional placeholders therefore keeps each label with its value.
//!
//! Idempotency: templates that keep the callee text match their own
//! output. Rename the function to stay re-runnable.
//!
//! The call is replaced up to the end of its argument list, so a trailing
//! closure after it survives (`CallShape::Fields`).

#[cfg(test)]
fn rewrite(function: &str, template: &str, source_code: &str) -> String {
    crate::LANG.rewrite_calls(function, template, source_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renames_a_bare_call() {
        let src = "func f() { oldFn(a, b) }\n";
        assert_eq!(
            rewrite("oldFn", "newFn($args)", src),
            "func f() { newFn(a, b) }\n"
        );
    }

    #[test]
    fn renames_a_navigation_call() {
        let src = "func f() { Old.run(a) }\n";
        assert_eq!(
            rewrite("Old.run", "New.run($args)", src),
            "func f() { New.run(a) }\n"
        );
    }

    #[test]
    fn a_bare_name_does_not_match_a_navigation_call() {
        let src = "func f() { Old.run(a) }\n";
        assert_eq!(rewrite("run", "WRONG($args)", src), src);
    }

    #[test]
    fn argument_labels_travel_with_their_values() {
        let src = "func f() { Old.run(first: a, second: b) }\n";
        let out = rewrite("Old.run", "New.run($2, $1)", src);
        assert_eq!(out, "func f() { New.run(second: b, first: a) }\n");
    }

    #[test]
    fn handles_zero_args() {
        let src = "func f() { x() }\n";
        assert_eq!(rewrite("x", "y($args)", src), "func f() { y() }\n");
    }

    #[test]
    fn rewrite_is_idempotent_when_the_function_is_renamed() {
        let src = "func f() { Old.run(a) }\n";
        let once = rewrite("Old.run", "New.run($args)", src);
        let twice = rewrite("Old.run", "New.run($args)", &once);
        assert_eq!(once, twice);
    }

    #[test]
    fn a_subscript_is_not_a_call() {
        let src = "func f() { let c = list[0]; let d = list(0) }\n";
        assert_eq!(
            rewrite("list", "g($args)", src),
            "func f() { let c = list[0]; let d = g(0) }\n"
        );
    }

    #[test]
    fn trailing_closures_survive() {
        let src = "func f() { run(1) { $0 } done: { } }\n";
        assert_eq!(
            rewrite("run", "go($args)", src),
            "func f() { go(1) { $0 } done: { } }\n"
        );
    }

    #[test]
    fn an_optional_call_is_not_the_plain_one() {
        let src = "func f() { a?(1); a?.f(2) }\n";
        assert_eq!(rewrite("a", "b($args)", src), src);
        assert_eq!(
            rewrite("a?", "b?($args)", src),
            "func f() { b?(1); a?.f(2) }\n"
        );
    }

    #[test]
    fn absent_target_returns_input_unchanged() {
        let src = "func f() { other(1) }\n";
        assert_eq!(rewrite("oldFn", "newFn($args)", src), src);
    }
}
