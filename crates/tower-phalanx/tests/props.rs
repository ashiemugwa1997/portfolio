use proptest::prelude::*;
use tower_phalanx::{clean_path, safe_next};

proptest! {
    #[test]
    fn cleaned_paths_never_climb_or_go_absolute(path in "[a-z./\\\\\\x00]{0,40}") {
        if let Some(clean) = clean_path(&path) {
            prop_assert!(!clean.is_empty());
            prop_assert!(!clean.starts_with('/'));
            prop_assert!(!clean.split('/').any(|s| s == ".." || s == "." || s.is_empty()));
            prop_assert!(!clean.contains(['\\', '\0']));
        }
    }

    #[test]
    fn redirects_never_leave_the_host(next in "[a-z:/\\\\@.?#]{0,30}") {
        if let Some(target) = safe_next(&next, "app.example", true) {
            let seen = target.replace('\\', "/");
            prop_assert!(!seen.starts_with("//"));
            if let Some(i) = seen.find(':').filter(|&i| !seen[..i].contains(['/', '?', '#'])) {
                let rest = &seen[i + 1..];
                prop_assert!(rest.starts_with("//app.example"));
                let host = rest[2..].split(['/', '?', '#']).next().unwrap();
                prop_assert_eq!(host, "app.example");
            }
        }
    }
}
