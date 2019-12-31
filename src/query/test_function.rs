use crate::parser::model::{FnArg, TestFunction};
use crate::query::context::JsonPathEvalContext;
use crate::query::queryable::Queryable;
use crate::query::state::{Data, Pointer, State};
use crate::query::Query;
use regex::Regex;
use std::borrow::Cow;
use std::iter::Peekable;
use std::str::Chars;

impl TestFunction {
    pub fn apply<'a, T: Queryable>(&self, state: State<'a, T>) -> State<'a, T> {
        self.process(state)
    }
}

impl Query for FnArg {
    fn process_with_context<'a, T: Queryable>(
        &self,
        step: State<'a, T>,
        ctx: &mut JsonPathEvalContext,
    ) -> State<'a, T> {
        match self {
            FnArg::Literal(lit) => lit.process_with_context(step, ctx),
            FnArg::Test(test) => test.process_with_context(step, ctx),
            FnArg::Filter(filter) => filter.process_with_context(step, ctx),
        }
    }
}

impl Query for TestFunction {
    fn process_with_context<'a, T: Queryable>(
        &self,
        state: State<'a, T>,
        ctx: &mut JsonPathEvalContext,
    ) -> State<'a, T> {
        match self {
            TestFunction::Length(arg) => length(arg.process_with_context(state, ctx)),
            TestFunction::Count(arg) => count(arg.process_with_context(state, ctx)),
            TestFunction::Match(lhs, rhs) => regex(
                lhs.process_with_context(state.clone(), ctx),
                rhs.process_with_context(state, ctx),
                false,
                ctx,
            ),
            TestFunction::Search(lhs, rhs) => regex(
                lhs.process_with_context(state.clone(), ctx),
                rhs.process_with_context(state, ctx),
                true,
                ctx,
            ),
            TestFunction::Custom(name, args) => custom(name, args, state, ctx),
            TestFunction::Value(arg) => value(arg.process_with_context(state, ctx)),
            _ => State::nothing(state.root),
        }
    }
}

fn custom<'a, T: Queryable>(
    name: &str,
    args: &Vec<FnArg>,
    state: State<'a, T>,
    ctx: &mut JsonPathEvalContext,
) -> State<'a, T> {
    let args = args
        .into_iter()
        .map(|v| v.process_with_context(state.clone(), ctx))
        .flat_map(|v| match v.data {
            Data::Value(v) => vec![Cow::Owned(v)],
            Data::Ref(Pointer { inner, .. }) => vec![Cow::Borrowed(inner)],
            Data::Refs(v) => v.into_iter().map(|v| Cow::Borrowed(v.inner)).collect(),
            _ => vec![],
        })
        .collect::<Vec<_>>();

    State::data(
        state.root,
        Data::Value(Queryable::extension_custom(name, args)),
    )
}

/// Returns the length/size of the object.
///
/// # Returns
///
/// Returns a `Progress` enum containing either:
/// - `Progress::Data` with a vector of references to self and the query path for strings/arrays/objects
/// - `Progress::Nothing` for other types
///
/// The returned length follows JSON path length() function semantics based on the type:
/// - String type: Number of Unicode scalar values
/// - Array type: Number of elements
/// - Object type: Number of members
/// - Other types: Nothing
fn length<T: Queryable>(state: State<T>) -> State<T> {
    let from_item = |item: &T| {
        if let Some(v) = item.as_str() {
            State::i64(v.chars().count() as i64, state.root)
        } else if let Some(items) = item.as_array() {
            State::i64(items.len() as i64, state.root)
        } else if let Some(items) = item.as_object() {
            State::i64(items.len() as i64, state.root)
        } else {
            State::nothing(state.root)
        }
    };

    match state.data {
        Data::Ref(Pointer { inner, .. }) => from_item(inner),
        Data::Refs(items) => State::i64(items.len() as i64, state.root),
        Data::Value(item) => from_item(&item),
        Data::Nothing => State::nothing(state.root),
    }
}

/// The count() function extension provides a way
/// to obtain the number of nodes in a nodelist
/// and make that available for further processing in the filter expression
fn count<T: Queryable>(state: State<T>) -> State<T> {
    let to_state = |count: i64| State::i64(count, state.root);

    match state.data {
        Data::Ref(..) | Data::Value(..) => to_state(1),
        Data::Refs(items) => to_state(items.len() as i64),
        Data::Nothing => State::nothing(state.root),
    }
}
/// The match() function extension provides
/// a way to check whether (the entirety of; see Section 2.4.7)
/// a given string matches a given regular expression,
/// which is in the form described in [RFC9485].
///
/// Its arguments are instances of ValueType
/// (possibly taken from a singular query,
/// as for the first argument in the example above).
/// If the first argument is not a string
/// or the second argument is not a string conforming to [RFC9485],
/// the result is LogicalFalse. Otherwise, the string that is the first argument is matched against
/// the I-Regexp contained in the string that is the second argument; the result is LogicalTrue
/// if the string matches the I-Regexp and is LogicalFalse otherwise.
fn regex<'a, T: Queryable>(
    lhs: State<'a, T>,
    rhs: State<'a, T>,
    substr: bool,
    ctx: &mut JsonPathEvalContext,
) -> State<'a, T> {
    let to_state = |b| State::bool(b, lhs.root);
    let regex = |v: &str, r: &Regex| {
        if substr {
            r.find(v).is_some()
        } else {
            r.is_match(v)
        }
    };
    let to_str = |s: State<'a, T>| match s.data {
        Data::Value(v) => v.as_str().map(|s| s.to_string()),
        Data::Ref(Pointer { inner, .. }) => inner.as_str().map(|s| s.to_string()),
        _ => None,
    };

    match (to_str(lhs), to_str(rhs)) {
        (Some(lhs), Some(rhs)) => ctx
            .regex(&prepare_regex(rhs, substr))
            .map(|re| to_state(regex(&lhs, &re)))
            .unwrap_or(to_state(false)),
        _ => to_state(false),
    }
}

/// Translates an I-Regexp ([RFC9485]) into the syntax of the `regex` crate.
///
/// - `.` matches any character except `\n` and `\r` (RFC9485, section 5.3), but the crate's `.`
///   also matches `\r`, so `.` outside a character class becomes `[^\n\r]`.
/// - `^` and `$` are ordinary characters, so they are escaped outside a character class.
/// - Inside a character class, `&` and `~` are escaped and a `-` that is not a range operator is
///   escaped, because the crate would read `&&`, `~~` and `--` as set operations.
///
/// For match() the whole pattern is anchored, so `a|b` does not match "ab".
fn prepare_regex(pattern: String, substring: bool) -> String {
    let mut translated = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                translated.push(c);
                if let Some(escaped) = chars.next() {
                    translated.push(escaped);
                }
            }
            '[' => {
                translated.push(c);
                if chars.next_if_eq(&'^').is_some() {
                    translated.push('^');
                }
                translate_class(&mut chars, &mut translated);
            }
            '.' => translated.push_str(r"[^\n\r]"),
            '^' | '$' => {
                translated.push('\\');
                translated.push(c);
            }
            _ => translated.push(c),
        }
    }

    if substring {
        translated
    } else {
        format!("^(?:{translated})$")
    }
}

/// Copies the rest of a character class, up to and including its closing `]`.
fn translate_class(chars: &mut Peekable<Chars<'_>>, translated: &mut String) {
    // Whether the previous item is a single character that a `-` can turn into a range.
    let mut range_start = false;
    while let Some(c) = chars.next() {
        match c {
            ']' => {
                translated.push(c);
                return;
            }
            '\\' => {
                translated.push(c);
                let escaped = chars.next();
                if let Some(escaped) = escaped {
                    translated.push(escaped);
                }
                range_start = !matches!(escaped, Some('p' | 'P'));
                if !range_start {
                    for property in chars.by_ref() {
                        translated.push(property);
                        if property == '}' {
                            break;
                        }
                    }
                }
            }
            '-' if range_start && !matches!(chars.peek(), None | Some(']' | '-')) => {
                translated.push(c);
                if let Some(end) = chars.next() {
                    translated.push(end);
                    if end == '\\' {
                        translated.extend(chars.next());
                    }
                }
                range_start = false;
            }
            '-' | '&' | '~' => {
                translated.push('\\');
                translated.push(c);
                range_start = c != '-';
            }
            _ => {
                translated.push(c);
                range_start = true;
            }
        }
    }
}

fn value<T: Queryable>(state: State<T>) -> State<T> {
    match state.data {
        Data::Ref(..) | Data::Value(..) => state,
        Data::Refs(items) if items.len() == 1 => {
            State::data(state.root, Data::Ref(items[0].clone()))
        }
        _ => State::nothing(state.root),
    }
}

#[cfg(test)]
mod tests {
    use crate::parser::model::Segment;
    use crate::parser::model::Selector;
    use crate::parser::model::Test;
    use crate::parser::model::TestFunction;
    use crate::query::context::JsonPathEvalContext;
    use crate::query::state::{Data, Pointer, State};
    use crate::query::test_function::{regex, FnArg};
    use crate::query::Query;
    use crate::{arg, q_segment, segment, selector, test, test_fn};
    use serde_json::json;

    #[test]
    fn test_len() {
        let json = json!({"array": [1,2,3]});
        let state = State::root(&json);

        let query = test_fn!(length arg!(t test!(@ segment!(selector!(array)))));
        let res = query.process(state);

        assert_eq!(res.ok_val(), Some(json!(3)));
    }

    #[test]
    fn test_match_1() {
        let json = json!({"a": "abc sdgfudsf","b": "abc.*"});
        let state = State::root(&json);

        let query = test_fn!(match
            arg!(t test!(@ segment!(selector!(a)))),
            arg!(t test!(@ segment!(selector!(b))))
        );
        let res = query.process(state);

        assert_eq!(res.ok_val(), Some(json!(true)));
    }

    #[test]
    fn test_count_1() {
        let json = json!({"array": [1,2,3]});
        let state = State::root(&json);

        let query = test_fn!(count arg!(t test!(@ segment!(selector!(array)))));
        let res = query.process(state);

        assert_eq!(res.ok_val(), Some(json!(1)));
    }

    #[test]
    fn test_search() {
        let json = json!("123");
        let state = State::root(&json);
        let reg = State::str("[a-z]+", &json);

        let res = regex(state, reg, true, &mut JsonPathEvalContext::default());

        assert_eq!(res.ok_val(), Some(json!(false)));
    }

    #[test]
    fn test_match() {
        let json = json!("bbab");
        let state = State::root(&json);
        let reg = State::str("^b.?b$", &json);

        let res = regex(state, reg, false, &mut JsonPathEvalContext::default());

        assert_eq!(res.ok_val(), Some(json!(false)));
    }

    fn regex_matches(pattern: &str, value: &str, substring: bool) -> bool {
        let json = json!(value);
        let res = regex(
            State::root(&json),
            State::str(pattern, &json),
            substring,
            &mut JsonPathEvalContext::default(),
        );
        res.ok_val() == Some(json!(true))
    }

    #[test]
    fn test_anchors_are_ordinary_characters() {
        assert!(regex_matches("^ab", "^ab", false));
        assert!(!regex_matches("^ab", "ab", false));
        assert!(regex_matches("bc$", "bc$", false));
        assert!(!regex_matches("bc$", "bc", false));
        assert!(regex_matches("a^b", "a^b", false));
        assert!(regex_matches("a$b", "a$b", false));
        assert!(regex_matches("^b", "a^bc", true));
        assert!(!regex_matches("^b", "bc", true));
        assert!(regex_matches("b$", "ab$c", true));
        assert!(!regex_matches("b$", "ab", true));
        assert!(regex_matches("[^^]", "a", false));
        assert!(!regex_matches("[^^]", "^", false));
    }

    #[test]
    fn test_class_operators_are_ordinary_characters() {
        for c in ["a", "b", "&"] {
            assert!(regex_matches("[a&&b]", c, false), "{c}");
        }
        for c in ["a", "b", "~"] {
            assert!(regex_matches("[a~~b]", c, false), "{c}");
        }
        for c in ["+", "-"] {
            assert!(regex_matches("[+--]", c, false), "{c}");
        }
        assert!(!regex_matches("[+--]", ",", false));
        assert!(regex_matches("[a-c-e]", "-", false));
        assert!(!regex_matches("[a-c-e]", "d", false));
    }

    #[test]
    fn test_class_ranges_are_kept() {
        assert!(regex_matches("[&-+]", "(", false));
        assert!(!regex_matches("[&-+]", "-", false));
        assert!(regex_matches("[\\--/]", ".", false));
        assert!(regex_matches("[a-c~]", "b", false));
        assert!(regex_matches("[\\p{L}&]", "&", false));
        assert!(regex_matches("[\\p{L}-]", "-", false));
        assert!(regex_matches("[\\p{L}-]", "\u{e9}", false));
    }
}
