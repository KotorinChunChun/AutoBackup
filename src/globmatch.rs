//! 除外パターンの照合（FR-90〜93）。
//!
//! サポートするのは `*`（0 文字以上の任意）と `?`（任意 1 文字）のみ。
//! 大文字小文字は区別しない。パターンに `/` を含む場合はサブフォルダからの
//! 相対パスに、含まない場合はファイル名／ディレクトリ名に対して照合する。

#[derive(Clone, Debug)]
struct Pattern {
    chars: Vec<char>,
    against_path: bool,
    prefix: String,
}

#[derive(Clone, Debug, Default)]
pub struct Patterns {
    pats: Vec<Pattern>,
}

impl Patterns {
    pub fn new(list: &[String]) -> Self {
        let pats = list
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| {
                let normalized = s.replace('\\', "/").to_lowercase();
                Pattern {
                    against_path: normalized.contains('/'),
                    chars: normalized.chars().collect(),
                    prefix: String::new(),
                }
            })
            .collect();
        Self { pats }
    }

    pub fn is_empty(&self) -> bool {
        self.pats.is_empty()
    }

    pub fn scoped(list: &[String], prefix: &str, local: &[String]) -> Self {
        let mut result = Self::new(list);
        for pat in &mut result.pats {
            if pat.against_path {
                pat.prefix = prefix.to_lowercase();
            }
        }
        let mut boundaries = Self::new(local);
        for pat in &mut boundaries.pats {
            if pat.chars.iter().collect::<String>() != ".git" {
                pat.against_path = true;
            }
        }
        result.pats.extend(boundaries.pats);
        result
    }

    /// `rel` はサブフォルダからの相対パス（`/` 区切り）、`name` は末端の名前。
    pub fn matches(&self, rel: &str, name: &str) -> bool {
        if self.pats.is_empty() {
            return false;
        }
        let rel_l: Vec<char> = rel.to_lowercase().chars().collect();
        let name_l: Vec<char> = name.to_lowercase().chars().collect();
        self.pats.iter().any(|p| {
            let target = if p.against_path { &rel_l } else { &name_l };
            if p.against_path && !p.prefix.is_empty() {
                let scoped: Vec<char> = format!("{}{rel}", p.prefix)
                    .to_lowercase()
                    .chars()
                    .collect();
                wildcard_match(&p.chars, &scoped)
            } else {
                wildcard_match(&p.chars, target)
            }
        })
    }

    pub fn reason(&self, rel: &str, name: &str) -> Option<String> {
        let rel: Vec<char> = rel.to_lowercase().chars().collect();
        let name: Vec<char> = name.to_lowercase().chars().collect();
        self.pats
            .iter()
            .find(|p| {
                if p.against_path && !p.prefix.is_empty() {
                    let scoped: Vec<char> = p.prefix.chars().chain(rel.iter().copied()).collect();
                    wildcard_match(&p.chars, &scoped)
                } else {
                    wildcard_match(&p.chars, if p.against_path { &rel } else { &name })
                }
            })
            .map(|p| p.chars.iter().collect())
    }
}

/// バックトラッキング付きのワイルドカード照合。
fn wildcard_match(pat: &[char], text: &[char]) -> bool {
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;

    while ti < text.len() {
        if pi < pat.len() && (pat[pi] == '?' || pat[pi] == text[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < pat.len() && pat[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            // 直前の `*` に 1 文字余分に消費させてやり直す。
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < pat.len() && pat[pi] == '*' {
        pi += 1;
    }
    pi == pat.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pats(list: &[&str]) -> Patterns {
        Patterns::new(&list.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn plain_name_match() {
        let p = pats(&["node_modules", ".git"]);
        assert!(p.matches("a/node_modules", "node_modules"));
        assert!(p.matches(".git", ".git"));
        assert!(!p.matches("src", "src"));
    }

    #[test]
    fn wildcards() {
        let p = pats(&["*.tmp", "~$*", "file?.txt"]);
        assert!(p.matches("a/b.tmp", "b.tmp"));
        assert!(p.matches("~$book.xlsx", "~$book.xlsx"));
        assert!(p.matches("file1.txt", "file1.txt"));
        assert!(!p.matches("file10.txt", "file10.txt"));
        assert!(!p.matches("b.tmpx", "b.tmpx"));
    }

    #[test]
    fn case_insensitive() {
        let p = pats(&["Thumbs.db"]);
        assert!(p.matches("x/THUMBS.DB", "THUMBS.DB"));
    }

    #[test]
    fn path_pattern_uses_relative_path() {
        let p = pats(&["build/*"]);
        assert!(p.matches("build/out.o", "out.o"));
        assert!(!p.matches("src/build", "build"));
    }

    #[test]
    fn backslash_in_pattern_is_normalized() {
        let p = pats(&[r"target\debug"]);
        assert!(p.matches("target/debug", "debug"));
    }

    #[test]
    fn star_only_matches_everything() {
        assert!(wildcard_match(
            &['*'],
            &"anything".chars().collect::<Vec<_>>()
        ));
        assert!(wildcard_match(&['*'], &[]));
    }
}
