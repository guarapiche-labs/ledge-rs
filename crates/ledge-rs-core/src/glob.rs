//! Linear-time wildcard matching (`*` and `?`) for branch and repository names.

/// Match `name` against `pattern`, where `*` matches any byte sequence
/// (including empty) and `?` matches any single byte.
///
/// Uses an iterative two-pointer algorithm (`O(|pattern| * |name|)` worst-case
/// time, `O(1)` space) so patterns with repeated `*` wildcards never trigger
/// exponential recursive backtracking.
#[must_use]
pub fn glob_match(pattern: &str, name: &str) -> bool {
    let p = pattern.as_bytes();
    let n = name.as_bytes();
    let (mut pi, mut ni) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut match_ni = 0usize;

    while ni < n.len() {
        if pi < p.len() && (p[pi] == b'?' || p[pi] == n[ni]) {
            pi += 1;
            ni += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            match_ni = ni;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            match_ni += 1;
            ni = match_ni;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::glob_match;

    #[test]
    fn basic_wildcards_and_edges() {
        assert!(glob_match("", ""));
        assert!(glob_match("*", ""));
        assert!(glob_match("***", ""));
        assert!(!glob_match("?", ""));
        assert!(!glob_match("", "a"));

        assert!(glob_match("*", "anything"));
        assert!(glob_match("main", "main"));
        assert!(!glob_match("main", "main2"));
        assert!(glob_match("bronze-*", "bronze-sales"));
        assert!(glob_match("bronze-*", "bronze-"));
        assert!(!glob_match("bronze-*", "silver"));
        assert!(glob_match("*-prod-*", "eu-prod-sales"));
        assert!(!glob_match("*-prod-*", "eu-dev-sales"));
        assert!(glob_match("team-?", "team-a"));
        assert!(!glob_match("team-?", "team-ab"));
        assert!(glob_match("a*?b", "axb"));
        assert!(glob_match("a*?b", "axxxb"));
        assert!(!glob_match("a*?b", "ab"));
    }

    /// Regression test for #144: 30+ alternating `*a` wildcards in a valid
    /// 63-char pattern caused `O(2^k)` recursive backtracking and hung worker
    /// threads on the old matcher.
    #[test]
    fn adversarial_multi_wildcard_is_linear_time() {
        let pattern = format!("{}*b", "*a".repeat(30));
        assert!(pattern.len() <= 63);
        let non_matching = "a".repeat(128);
        let matching = format!("{}b", "a".repeat(128));

        let start = Instant::now();
        for _ in 0..100 {
            assert!(!glob_match(&pattern, &non_matching));
            assert!(glob_match(&pattern, &matching));
        }
        assert!(
            start.elapsed() < Duration::from_millis(100),
            "glob took {:?}",
            start.elapsed()
        );
    }
}
