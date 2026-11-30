//! The entries an upload of the contents of a host directory leaves out.
//!
//! [`UploadOptions`] lists exclusion patterns, globs relative to the host
//! directory: `*` stands for any characters of one path component, `?` for
//! one character, and `**`, as a whole component, for any number of
//! components. A pattern matches an entry by its whole relative path, and a
//! directory left out takes everything under it. The patterns are read when
//! the upload starts, and one that cannot be read refuses the upload before
//! anything is sent; nothing else is left out, `.git` included.

use crate::error::{Error, Result};

/// Options of [`Sandbox::upload_dir_contents`](super::Sandbox::upload_dir_contents):
/// the entries left out.
///
/// ```
/// use docker_sandbox::sandbox::UploadOptions;
///
/// let options = UploadOptions::default().with_exclude(["node_modules", "**/__pycache__", "*.log"]);
/// assert_eq!(options.exclude.len(), 3);
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UploadOptions {
    /// Exclusion patterns, globs relative to the host directory, such as
    /// `node_modules`, `target/**/*.o` or `**/__pycache__`.
    pub exclude: Vec<String>,
}

/// One component of an exclusion pattern.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    /// `**`: any number of components, none included.
    Any,
    /// A glob matching one component, with `*` and `?`.
    Glob(Vec<char>),
}

/// An exclusion pattern, read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Pattern(Vec<Segment>);

impl UploadOptions {
    /// Leaves out the entries `patterns` match, globs relative to the host
    /// directory, added to those already given.
    #[must_use]
    pub fn with_exclude(mut self, patterns: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.exclude.extend(patterns.into_iter().map(Into::into));
        self
    }

    /// The exclusion patterns, read.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRequest`] for a pattern that is empty, absolute, or
    /// holds an empty, `.` or `..` component, or `**` within a component.
    pub(crate) fn patterns(&self) -> Result<Vec<Pattern>> {
        self.exclude
            .iter()
            .map(|text| Pattern::parse(text))
            .collect()
    }
}

impl Pattern {
    /// Reads the pattern `text`.
    fn parse(text: &str) -> Result<Self> {
        let invalid = |why: &str| {
            Error::InvalidRequest(format!(
                "exclusion pattern {text:?}: {why}, as patterns are relative to the directory \
                 uploaded"
            ))
        };
        if text.is_empty() {
            return Err(invalid("it is empty"));
        }
        if text.starts_with('/') {
            return Err(invalid("it is absolute"));
        }
        text.split('/')
            .map(|component| match component {
                "" => Err(invalid("it holds an empty component")),
                "." | ".." => Err(invalid("it holds a . or .. component")),
                "**" => Ok(Segment::Any),
                glob if glob.contains("**") => Err(invalid("** stands for whole components only")),
                glob => Ok(Segment::Glob(glob.chars().collect())),
            })
            .collect::<Result<_>>()
            .map(Self)
    }

    /// Whether the pattern matches the entry of relative path `path`, given
    /// by its components.
    pub(crate) fn matches(&self, path: &[&str]) -> bool {
        segments_match(&self.0, path)
    }
}

/// Whether `segments` match the components `path`, all of them.
fn segments_match(segments: &[Segment], path: &[&str]) -> bool {
    match segments.split_first() {
        None => path.is_empty(),
        Some((Segment::Any, rest)) => {
            (0..=path.len()).any(|skip| segments_match(rest, &path[skip..]))
        }
        Some((Segment::Glob(glob), rest)) => path
            .split_first()
            .is_some_and(|(first, tail)| glob_matches(glob, first) && segments_match(rest, tail)),
    }
}

/// Whether the glob `glob`, with `*` and `?`, matches the component
/// `component`.
fn glob_matches(glob: &[char], component: &str) -> bool {
    let text: Vec<char> = component.chars().collect();
    let (mut g, mut t) = (0, 0);
    // The last `*` seen, and where its match ends in the text, to come back
    // to it with one more character when what follows fails.
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        match glob.get(g) {
            Some('*') => {
                star = Some((g, t));
                g += 1;
            }
            Some(&c) if c == '?' || c == text[t] => {
                g += 1;
                t += 1;
            }
            _ => match star {
                Some((at, end)) => {
                    g = at + 1;
                    t = end + 1;
                    star = Some((at, end + 1));
                }
                None => return false,
            },
        }
    }
    glob[g..].iter().all(|&c| c == '*')
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `pattern` matches the relative path `path`.
    fn matched(pattern: &str, path: &str) -> bool {
        let components: Vec<&str> = path.split('/').collect();
        Pattern::parse(pattern).unwrap().matches(&components)
    }

    #[test]
    fn globs_match_one_component() {
        assert!(matched("node_modules", "node_modules"));
        assert!(!matched("node_modules", "web/node_modules"));
        assert!(matched("*.log", "run.log"));
        assert!(matched("*.log", ".log"));
        assert!(!matched("*.log", "logs/run.log"));
        assert!(matched("a*b*c", "aXXbYYbZc"));
        assert!(!matched("a*b*c", "aXXbYY"));
        assert!(matched("v?.txt", "v1.txt"));
        assert!(!matched("v?.txt", "v10.txt"));
        assert!(matched("*", "anything"));
        assert!(matched("**", "a/b/c"));
        assert!(matched("data/*.csv", "data/2026.csv"));
        assert!(matched("é?", "éé"));
    }

    #[test]
    fn double_stars_match_any_number_of_components() {
        assert!(matched("**/__pycache__", "__pycache__"));
        assert!(matched("**/__pycache__", "src/pkg/__pycache__"));
        assert!(!matched("**/__pycache__", "src/__pycache__/x.pyc"));
        assert!(matched("target/**/*.o", "target/a.o"));
        assert!(matched("target/**/*.o", "target/debug/deps/a.o"));
        assert!(!matched("target/**/*.o", "src/a.o"));
        assert!(matched("a/**", "a/b"));
        assert!(matched("a/**", "a"));
    }

    #[test]
    fn patterns_that_cannot_be_read_are_invalid_requests() {
        for (pattern, why) in [
            ("", "it is empty"),
            ("/abs", "it is absolute"),
            ("a//b", "an empty component"),
            ("dir/", "an empty component"),
            ("./a", "a . or .. component"),
            ("a/../b", "a . or .. component"),
            ("a**", "whole components only"),
        ] {
            let options = UploadOptions::default().with_exclude([pattern]);
            let error = options.patterns().unwrap_err();
            assert!(
                matches!(error, Error::InvalidRequest(ref m) if m.contains(why)),
                "{pattern:?}: {error}"
            );
        }
        let options = UploadOptions::default()
            .with_exclude(["a"])
            .with_exclude(vec![String::from("**/b")]);
        assert_eq!(options.exclude, ["a", "**/b"]);
        assert_eq!(options.patterns().unwrap().len(), 2);
    }
}
