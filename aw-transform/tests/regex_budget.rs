use aw_models::Event;
use aw_transform::classify::{tag, RegexRule, Rule};
use serde_json::json;

#[test]
fn rejects_oversized_compiled_rules_with_all_matching_options() {
    // Rules larger than the crate's default compilation budget still fail,
    // even when retrying outside the shared cache's smaller admission budget.
    for ignore_case in [false, true] {
        for select_keys in [None, Some(vec!["title".to_owned()])] {
            assert!(
                RegexRule::new("a{2000000}z", ignore_case, select_keys.clone()).is_err(),
                "accepted oversized regex: ignore_case={ignore_case}, select_keys={select_keys:?}"
            );
        }
    }
}

#[test]
fn rejects_oversized_compiled_field_rules() {
    for ignore_case in [false, true] {
        let fields = [("title".to_owned(), "a{2000000}z".to_owned())]
            .into_iter()
            .collect();
        assert!(
            RegexRule::from_fields(fields, ignore_case).is_err(),
            "accepted oversized field regex: ignore_case={ignore_case}"
        );
    }
}

#[test]
fn ordinary_field_rules_exceeding_the_cache_budget_still_compile_and_match() {
    for (pattern, text) in [
        ("foo.{0,300}bar", "fooabcdefghijbar"),
        (r"\w{10}", "abcdefghij"),
    ] {
        let fields = [("title".to_owned(), pattern.to_owned())]
            .into_iter()
            .collect();
        let rule = RegexRule::from_fields(fields, false).unwrap();
        let mut event = Event::default();
        event.data.insert("title".into(), json!(text));
        let tagged = tag(vec![event], &[("matched".into(), Rule::Regex(rule))]);
        assert_eq!(tagged[0].data["$tags"], json!(["matched"]), "{pattern}");
    }
}

#[test]
fn ordinary_and_fancy_rules_still_compile_and_match() {
    for (pattern, text) in [
        ("^(editor|terminal)$", "terminal"),
        ("foo.{0,300}bar", "fooabcdefghijbar"),
        (r"\w{10}", "abcdefghij"),
        (r"\w{0,100}", "abcdefghij"),
        ("^foo(?=bar)", "foobar"),
        (r"^(\w+) \1$", "same same"),
    ] {
        for ignore_case in [false, true] {
            for select_keys in [None, Some(vec!["title".to_owned()])] {
                let rule = RegexRule::new(pattern, ignore_case, select_keys).unwrap();
                let mut event = Event::default();
                event.data.insert(
                    "title".into(),
                    json!(if ignore_case {
                        text.to_uppercase()
                    } else {
                        text.to_owned()
                    }),
                );
                let tagged = tag(vec![event], &[("matched".into(), Rule::Regex(rule))]);
                assert_eq!(tagged[0].data["$tags"], json!(["matched"]), "{pattern}");
            }
        }
    }
}
