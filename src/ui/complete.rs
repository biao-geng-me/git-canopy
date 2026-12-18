//! The `/` prompt (graph path filter) and its path candidates.
//!
//! The candidates are the files and directories (`dir/`) in the trees of the repository's
//! worktree HEADs, which its worker lists (`watch::Calls::paths`). The word being typed (after
//! the last space) is completed: first the entries of the directory typed so far whose name
//! starts with what follows it (like a shell), then, unless the word ends in `/`, every other path whose
//! name or, after those, whole path contains it (case ignored), so `render` finds
//! `src/ui/render.rs`; last, fzf-style, paths that contain its letters in order with gaps
//! (`uirnd` finds `src/ui/render.rs`), tightest match first.

/// At most this many candidates are kept (the popup scrolls through them).
pub const MAX: usize = 200;

/// The `/` prompt while it is open.
#[derive(Default)]
pub struct Prompt {
    pub text: String,
    /// The highlighted candidate (`↑`/`↓`): the first one once a name is typed, none for an
    /// empty word or a directory (Enter then applies the text as it is).
    pub pick: Option<usize>,
    /// Candidates for the word being typed.
    pub cands: Vec<String>,
}

impl Prompt {
    pub fn new(text: String, paths: &[String]) -> Prompt {
        let mut p = Prompt {
            text,
            ..Prompt::default()
        };
        p.update(paths);
        p
    }

    /// The word being completed: after the last whitespace.
    pub fn word(&self) -> &str {
        let start = self.text.rfind(char::is_whitespace).map_or(0, |i| i + 1);
        &self.text[start..]
    }

    /// Recompute the candidates (after an edit, or when the paths arrive).
    pub fn update(&mut self, paths: &[String]) {
        self.cands = candidates(paths, self.word(), MAX);
        // A name typed: its best match is highlighted, so Enter takes it. Not after a `/`: Enter
        // there means the directory.
        let w = self.word();
        self.pick = (!w.is_empty() && !w.ends_with('/') && !self.cands.is_empty()).then_some(0);
    }

    /// Move the highlight by `delta` (wrapping; from nothing picked, down picks the first, up
    /// the last).
    pub fn move_pick(&mut self, delta: isize) {
        let n = self.cands.len() as isize;
        if n == 0 {
            return;
        }
        let next = match self.pick {
            None if delta > 0 => 0,
            None => n - 1,
            Some(i) => (i as isize + delta).rem_euclid(n),
        };
        self.pick = Some(next as usize);
    }

    /// Replace the word being typed with the highlighted candidate (else the first). A file
    /// gets a space after it, ready for the next path; a directory doesn't, so typing goes on
    /// inside it. Returns whether anything was taken.
    pub fn accept(&mut self, paths: &[String]) -> bool {
        let Some(c) = self.cands.get(self.pick.unwrap_or(0)).cloned() else {
            return false;
        };
        let start = self.text.len() - self.word().len();
        self.text.truncate(start);
        self.text.push_str(&c);
        if !c.ends_with('/') {
            self.text.push(' ');
        }
        self.update(paths);
        true
    }
}

/// The candidates for `word` among `paths` (sorted, directories ending in `/`), at most `max`.
pub fn candidates(paths: &[String], word: &str, max: usize) -> Vec<String> {
    let (dir, rest) = match word.rfind('/') {
        Some(i) => word.split_at(i + 1),
        None => ("", word),
    };
    let child = |p: &str| -> bool {
        let Some(tail) = p.strip_prefix(dir) else {
            return false;
        };
        let name = tail.strip_suffix('/').unwrap_or(tail);
        !name.is_empty() && !name.contains('/') && name.starts_with(rest)
    };
    let mut out: Vec<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|p| child(p))
        .take(max)
        .collect();
    if !rest.is_empty() && out.len() < max {
        let low = word.to_lowercase();
        let name = |p: &str| -> String {
            let p = p.strip_suffix('/').unwrap_or(p);
            p.rsplit('/').next().unwrap_or(p).to_lowercase()
        };
        let shown: std::collections::HashSet<&str> = out.iter().copied().collect();
        let mut by_name = Vec::new();
        let mut by_path = Vec::new();
        for p in paths.iter().map(String::as_str).filter(|p| !shown.contains(p)) {
            if name(p).contains(&low) {
                by_name.push(p);
            } else if p.to_lowercase().contains(&low) {
                by_path.push(p);
            }
            if by_name.len() >= max {
                break;
            }
        }
        out.extend(by_name.into_iter().chain(by_path));
        if out.len() < max {
            let shown: std::collections::HashSet<&str> = out.iter().copied().collect();
            let mut scattered: Vec<((usize, bool, usize), &str)> = paths
                .iter()
                .map(String::as_str)
                .filter(|p| !shown.contains(p))
                .filter_map(|p| scattered_score(&p.to_lowercase(), &low).map(|s| (s, p)))
                .collect();
            scattered.sort();
            out.extend(scattered.into_iter().map(|(_, p)| p));
        }
        out.truncate(max);
    }
    out.into_iter().map(str::to_string).collect()
}

/// How well `path` matches `word` as a subsequence (both lowercase), smaller is better: the
/// length of the tightest window found (forward to the first match, then back from its end, as
/// fzf v1 does), whether the match misses the last path component, and the path's length.
/// `None` when the letters aren't all there in order.
fn scattered_score(path: &str, word: &str) -> Option<(usize, bool, usize)> {
    let p: Vec<char> = path.chars().collect();
    let w: Vec<char> = word.chars().collect();
    if w.is_empty() {
        return None;
    }
    let name_start = path
        .trim_end_matches('/')
        .rfind('/')
        .map_or(0, |i| path[..i + 1].chars().count());
    let mut best: Option<(usize, bool, usize)> = None;
    let mut from = 0;
    // Every start of a forward match, so a tight window late in the path is found too.
    while let Some(off) = p[from..].iter().position(|&c| c == w[0]) {
        let start0 = from + off;
        let mut i = start0;
        let mut end = None;
        for (k, &c) in w.iter().enumerate() {
            match p[i..].iter().position(|&x| x == c) {
                Some(o) => {
                    i += o;
                    if k + 1 == w.len() {
                        end = Some(i);
                    }
                    i += 1;
                }
                None => break,
            }
        }
        let Some(end) = end else { break };
        // Back from the end: the latest start that still matches.
        let mut j = end;
        for &c in w.iter().rev().skip(1) {
            j = p[..j].iter().rposition(|&x| x == c)?;
        }
        let score = (end + 1 - j, end < name_start, p.len());
        if best.is_none_or(|b| score < b) {
            best = Some(score);
        }
        from = start0 + 1;
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths() -> Vec<String> {
        [
            "README.md",
            "src/",
            "src/main.rs",
            "src/ui/",
            "src/ui/mod.rs",
            "src/ui/render.rs",
            "tests/",
            "tests/render_test.rs",
        ]
        .map(String::from)
        .to_vec()
    }

    #[test]
    fn completes_by_directory_then_by_name() {
        let p = paths();
        assert_eq!(candidates(&p, "", 10), ["README.md", "src/", "tests/"]);
        assert_eq!(candidates(&p, "src/", 10), ["src/main.rs", "src/ui/"]);
        assert_eq!(candidates(&p, "src/u", 10)[0], "src/ui/");
        assert_eq!(candidates(&p, "ui/re", 10), ["src/ui/render.rs"]);
        assert_eq!(
            candidates(&p, "render", 10),
            ["src/ui/render.rs", "tests/render_test.rs"]
        );
        // A directory's own children first, then names elsewhere, then paths containing it.
        assert_eq!(candidates(&p, "t", 10)[0], "tests/");
        assert_eq!(
            candidates(&p, "UI", 10),
            ["src/ui/", "src/ui/mod.rs", "src/ui/render.rs"]
        );
        assert_eq!(candidates(&p, "ui", 1), ["src/ui/"]);
    }

    #[test]
    fn scattered_letters_come_last_tightest_first() {
        let p = paths();
        assert_eq!(candidates(&p, "uirnd", 10), ["src/ui/render.rs"]);
        // Substring matches first, then scattered ones by window size: `s…r…n…d` spans 6
        // characters in tests/render_test.rs, 11 in src/ui/render.rs.
        assert_eq!(candidates(&p, "rs", 10)[0], "src/main.rs");
        assert_eq!(candidates(&p, "srnd", 10), ["tests/render_test.rs", "src/ui/render.rs"]);
        assert!(candidates(&p, "zzz", 10).is_empty());
        assert_eq!(scattered_score("src/ui/render.rs", "rnd"), Some((4, false, 16)));
    }

    #[test]
    fn accepting_replaces_the_last_word() {
        let p = paths();
        let mut pr = Prompt::new("README.md src/u".into(), &p);
        assert_eq!(pr.pick, Some(0));
        assert!(pr.accept(&p));
        assert_eq!(pr.text, "README.md src/ui/");
        assert_eq!(pr.cands, ["src/ui/mod.rs", "src/ui/render.rs"]);
        assert_eq!(pr.pick, None);
        pr.move_pick(-1);
        assert!(pr.accept(&p));
        assert_eq!(pr.text, "README.md src/ui/render.rs ");
        assert_eq!(pr.pick, None);
        pr.text.push_str("REA");
        pr.update(&p);
        assert_eq!(pr.pick, Some(0));
    }
}
