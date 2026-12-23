//! Search helpers shared by `ccs session search`: a raw-bytes keyword prefilter that
//! lets the search skip JSON parsing for files that cannot match, and detection of the
//! project the caller is working in.

use aho_corasick::{AhoCorasick, MatchKind};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::parser::ConversationSession;
use crate::session_model::SessionSummary;

/// Which of the query keywords occur somewhere in a file's raw bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeywordPresence {
    /// Every keyword occurs: the file may hold an AND match.
    All,
    /// Some but not all keywords occur: the file can only produce OR matches.
    Some,
    /// No keyword occurs: the file cannot match at all.
    None,
}

/// Case-insensitive byte scan that answers "could this file match?" without parsing it.
///
/// Keywords that cannot be checked on raw JSONL bytes are treated as always present, so
/// the prefilter only ever errs toward scanning a file:
/// - characters JSON escapes (`"`, `\`, control chars), which appear escaped on disk;
/// - cased non-ASCII letters, whose Unicode case folding a byte-level ASCII-insensitive
///   scan cannot reproduce.
pub struct KeywordPrefilter {
    matcher: Option<AhoCorasick>,
    /// Keyword index for each matcher pattern.
    pattern_keyword: Vec<usize>,
    /// Keywords that cannot be checked and count as present.
    always_present: Vec<bool>,
    max_pattern_len: usize,
}

const CHUNK_SIZE: usize = 8 * 1024 * 1024;

impl KeywordPrefilter {
    /// Build a prefilter for already-lowercased keywords.
    pub fn new(keywords_lower: &[String]) -> Self {
        let mut patterns = Vec::new();
        let mut pattern_keyword = Vec::new();
        let mut always_present = vec![false; keywords_lower.len()];
        for (idx, keyword) in keywords_lower.iter().enumerate() {
            if keyword.is_empty() || !is_byte_checkable(keyword) {
                always_present[idx] = true;
                continue;
            }
            patterns.push(keyword.clone());
            pattern_keyword.push(idx);
        }
        let max_pattern_len = patterns.iter().map(|p| p.len()).max().unwrap_or(0);
        let matcher = if patterns.is_empty() {
            None
        } else {
            AhoCorasick::builder()
                .ascii_case_insensitive(true)
                .match_kind(MatchKind::Standard)
                .build(&patterns)
                .ok()
        };
        if matcher.is_none() {
            always_present.iter_mut().for_each(|p| *p = true);
        }
        Self {
            matcher,
            pattern_keyword,
            always_present,
            max_pattern_len,
        }
    }

    /// Scan `path` in bounded chunks and report which keywords it contains.
    pub fn presence(&self, path: &Path) -> io::Result<KeywordPresence> {
        let file = File::open(path)?;
        self.presence_from_reader(file)
    }

    fn presence_from_reader<R: Read>(&self, mut reader: R) -> io::Result<KeywordPresence> {
        let mut found = self.always_present.clone();
        let total = found.len();
        let Some(matcher) = self.matcher.as_ref() else {
            return Ok(classify(&found, total));
        };

        // Carry the last `max_pattern_len - 1` bytes into the next chunk so matches that
        // straddle a chunk boundary are still seen.
        let overlap = self.max_pattern_len.saturating_sub(1);
        let mut buf = vec![0u8; CHUNK_SIZE + overlap];
        let mut carried = 0usize;
        loop {
            let read = read_full(&mut reader, &mut buf[carried..])?;
            let filled = carried + read;
            if filled == 0 {
                break;
            }
            for m in matcher.find_overlapping_iter(&buf[..filled]) {
                found[self.pattern_keyword[m.pattern().as_usize()]] = true;
            }
            if found.iter().all(|f| *f) || read == 0 {
                break;
            }
            let keep = overlap.min(filled);
            buf.copy_within(filled - keep..filled, 0);
            carried = keep;
        }
        Ok(classify(&found, total))
    }
}

fn classify(found: &[bool], total: usize) -> KeywordPresence {
    let hits = found.iter().filter(|f| **f).count();
    if total > 0 && hits == total {
        KeywordPresence::All
    } else if hits > 0 {
        KeywordPresence::Some
    } else {
        KeywordPresence::None
    }
}

fn read_full<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn is_byte_checkable(keyword: &str) -> bool {
    keyword.chars().all(|c| {
        if c.is_ascii() {
            !(c == '"' || c == '\\' || c.is_ascii_control())
        } else {
            !c.is_lowercase() && !c.is_uppercase()
        }
    })
}

/// Project the caller is most likely asking about.
///
/// Prefers the project of the running agent session (`current_session_id`), then the
/// session whose recorded cwd is the closest ancestor of `cwd`, then a project whose
/// name equals the cwd basename.
pub fn detect_current_project(
    sessions: &[SessionSummary],
    current_session_id: Option<&str>,
    cwd: Option<&Path>,
) -> Option<String> {
    if let Some(id) = current_session_id.filter(|id| !id.is_empty()) {
        if let Some(session) = sessions.iter().find(|s| s.session_id == id) {
            return Some(session.project_name.clone());
        }
    }

    let cwd = cwd?;
    let best = sessions
        .iter()
        .filter_map(|s| {
            let session_cwd = Path::new(s.cwd.as_deref()?);
            cwd.starts_with(session_cwd)
                .then(|| (session_cwd.components().count(), &s.project_name))
        })
        .max_by_key(|(depth, _)| *depth);
    if let Some((_, name)) = best {
        return Some(name.clone());
    }

    let basename = cwd.file_name()?.to_str()?;
    sessions
        .iter()
        .find(|s| s.project_name == basename)
        .map(|s| s.project_name.clone())
}

/// Which sessions a search scoped to one project should cover.
///
/// A project's own sessions always match. Sessions recorded in a subdirectory of one
/// of the project's working directories match too, so searching from a parent folder
/// (e.g. `ux-workspace`) also finds work done in `ux-workspace/projects/ppt-optimization`,
/// which ccs names after the deeper folder. The home directory and its ancestors never
/// act as roots: a session started in `~` would otherwise pull in nearly everything.
pub struct ProjectSearchScope {
    project: String,
    roots: Vec<Vec<String>>,
}

impl ProjectSearchScope {
    pub fn new(sessions: &[SessionSummary], project: &str, home: Option<&Path>) -> Self {
        let project = project.trim().to_string();
        let home = home.map(|h| path_components(&h.to_string_lossy()));
        let mut roots: Vec<Vec<String>> = Vec::new();
        for session in sessions {
            if !session.project_name.eq_ignore_ascii_case(&project) {
                continue;
            }
            let Some(cwd) = session.cwd.as_deref() else {
                continue;
            };
            let root = path_components(cwd);
            let covers_home = home.as_ref().is_some_and(|home| home.starts_with(&root));
            if !root.is_empty() && !covers_home && !roots.contains(&root) {
                roots.push(root);
            }
        }
        Self { project, roots }
    }

    pub fn contains(&self, session: &SessionSummary) -> bool {
        if session.project_name.eq_ignore_ascii_case(&self.project) {
            return true;
        }
        let Some(cwd) = session.cwd.as_deref() else {
            return false;
        };
        let cwd = path_components(cwd);
        self.roots
            .iter()
            .any(|root| cwd.len() > root.len() && cwd.starts_with(root))
    }
}

/// Path components split on both separators, so synced Windows cwds compare correctly
/// on Unix hosts (and vice versa).
pub(crate) fn path_components(path: &str) -> Vec<String> {
    path.split(['/', '\\'])
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

/// One searchable message stored in the text index.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexedMessage {
    /// `user` or `assistant` (or a source-specific role such as `tool` for Codex events).
    pub role: String,
    /// Message text plus tool inputs; for [`TOOL_ROLE`] records, error lines of tool
    /// output.
    pub content: String,
}

/// Role of indexed tool-output records (error lines only).
pub const TOOL_ROLE: &str = "tool";

/// Bumped whenever extraction changes, so stale indexes are rebuilt instead of reused.
const INDEX_FORMAT_VERSION: u32 = 2;
/// Bytes hashed at the head of a source file to detect a rewrite before appending.
const HEAD_HASH_BYTES: u64 = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct IndexMeta {
    version: u32,
    source_path: PathBuf,
    /// Source bytes already indexed (always ends on a line boundary for Claude files).
    source_len: u64,
    source_mtime_ns: u128,
    head_hash: String,
    /// Valid prefix length of the records file; bytes beyond it are an interrupted append.
    records_len: u64,
}

/// Derived, rebuildable cache of the searchable text of each session file.
///
/// Raw session files are dominated by tool output and snapshots (searchable text is ~1%
/// of the bytes), so keyword search reads this index instead of re-parsing every JSONL
/// file. Claude files are indexed incrementally: an append-only growth only parses the
/// new tail. Any other change rebuilds that one entry.
pub struct SearchTextIndex {
    dir: PathBuf,
}

impl SearchTextIndex {
    /// Open (creating if needed) the index directory under the ccs config dir.
    pub fn open(config_dir: &Path) -> Result<Self> {
        let dir = config_dir.join("search-index");
        fs::create_dir_all(&dir)
            .with_context(|| format!("create search index dir {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }
        Ok(Self { dir })
    }

    fn paths(&self, source: &Path) -> (PathBuf, PathBuf) {
        let key = blake3::hash(source.to_string_lossy().as_bytes()).to_hex();
        let key = &key.as_str()[..32];
        (
            self.dir.join(format!("{key}.meta.json")),
            self.dir.join(format!("{key}.jsonl")),
        )
    }

    /// Indexed messages of a Claude Code JSONL session, updated incrementally.
    pub fn claude_messages(&self, source: &Path) -> Result<Vec<IndexedMessage>> {
        let (meta_path, records_path) = self.paths(source);
        let source_meta = fs::metadata(source)?;
        let len = source_meta.len();
        let mtime_ns = mtime_ns(&source_meta);

        if let Some(meta) = read_meta(&meta_path) {
            if meta.version == INDEX_FORMAT_VERSION && meta.source_path == source {
                if meta.source_len == len && meta.source_mtime_ns == mtime_ns {
                    if let Ok(records) = read_records(&records_path, meta.records_len) {
                        return Ok(records);
                    }
                } else if meta.source_len < len
                    && head_hash(source, meta.source_len)? == meta.head_hash
                {
                    if let Ok(mut records) = read_records(&records_path, meta.records_len) {
                        let (tail, consumed) = parse_claude_tail(source, meta.source_len)?;
                        let appended = append_records(&records_path, meta.records_len, &tail)?;
                        records.extend(tail);
                        let indexed_len = meta.source_len + consumed;
                        write_meta(
                            &meta_path,
                            &IndexMeta {
                                version: INDEX_FORMAT_VERSION,
                                source_path: source.to_path_buf(),
                                source_len: indexed_len,
                                source_mtime_ns: if indexed_len == len { mtime_ns } else { 0 },
                                head_hash: head_hash(source, indexed_len)?,
                                records_len: meta.records_len + appended,
                            },
                        )?;
                        return Ok(records);
                    }
                }
            }
        }

        // Full (re)build.
        let (records, consumed) = parse_claude_tail(source, 0)?;
        let written = write_records(&records_path, &records)?;
        write_meta(
            &meta_path,
            &IndexMeta {
                version: INDEX_FORMAT_VERSION,
                source_path: source.to_path_buf(),
                source_len: consumed,
                source_mtime_ns: if consumed == len { mtime_ns } else { 0 },
                head_hash: head_hash(source, consumed)?,
                records_len: written,
            },
        )?;
        Ok(records)
    }

    /// Indexed messages for a non-Claude source: rebuilt in full whenever the file changes.
    pub fn messages_with(
        &self,
        source: &Path,
        build: impl FnOnce() -> Vec<IndexedMessage>,
    ) -> Result<Vec<IndexedMessage>> {
        let (meta_path, records_path) = self.paths(source);
        let source_meta = fs::metadata(source)?;
        let len = source_meta.len();
        let mtime_ns = mtime_ns(&source_meta);
        if let Some(meta) = read_meta(&meta_path) {
            if meta.version == INDEX_FORMAT_VERSION
                && meta.source_path == source
                && meta.source_len == len
                && meta.source_mtime_ns == mtime_ns
            {
                if let Ok(records) = read_records(&records_path, meta.records_len) {
                    return Ok(records);
                }
            }
        }
        let records = build();
        let written = write_records(&records_path, &records)?;
        write_meta(
            &meta_path,
            &IndexMeta {
                version: INDEX_FORMAT_VERSION,
                source_path: source.to_path_buf(),
                source_len: len,
                source_mtime_ns: mtime_ns,
                head_hash: String::new(),
                records_len: written,
            },
        )?;
        Ok(records)
    }

    /// Drop index entries whose source is not in `live_sources`.
    pub fn retain_sources(&self, live_sources: &[&Path]) -> Result<usize> {
        let live: std::collections::HashSet<String> = live_sources
            .iter()
            .map(|p| {
                let (meta, _) = self.paths(p);
                meta.file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let mut removed = 0;
        for entry in fs::read_dir(&self.dir)?.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.contains(".tmp-") {
                // Staging file left by a crashed writer; give live writers time to rename.
                let stale = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > std::time::Duration::from_secs(600));
                if stale && fs::remove_file(entry.path()).is_ok() {
                    removed += 1;
                }
                continue;
            }
            let Some(key) = name.strip_suffix(".meta.json") else {
                continue;
            };
            if live.contains(&name) {
                continue;
            }
            let _ = fs::remove_file(self.dir.join(format!("{key}.jsonl")));
            if fs::remove_file(entry.path()).is_ok() {
                removed += 1;
            }
        }
        Ok(removed)
    }
}

fn mtime_ns(meta: &fs::Metadata) -> u128 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0)
}

fn head_hash(source: &Path, upto: u64) -> Result<String> {
    let mut file = File::open(source)?;
    let mut buf = Vec::new();
    (&mut file)
        .take(upto.min(HEAD_HASH_BYTES))
        .read_to_end(&mut buf)?;
    Ok(blake3::hash(&buf).to_hex().to_string())
}

/// Parse complete lines of a Claude JSONL file from `offset`, returning the extracted
/// messages and the number of bytes consumed (a trailing partial line is left for later).
fn parse_claude_tail(source: &Path, offset: u64) -> Result<(Vec<IndexedMessage>, u64)> {
    let mut file = File::open(source)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(file);
    let mut records = Vec::new();
    let mut consumed = 0u64;
    let mut line = Vec::new();
    // Tool name per tool_use id, so outputs of file-reading tools (code, not errors)
    // can be skipped. Ids from before `offset` are unknown and default to indexed.
    let mut tool_names: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    loop {
        line.clear();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 || line.last() != Some(&b'\n') {
            break;
        }
        consumed += read as u64;
        let text = String::from_utf8_lossy(&line);
        for entry in ConversationSession::entries_from_line(text.trim_end()) {
            let Some(message) = entry.message.as_ref() else {
                continue;
            };
            if entry.entry_type == "assistant" {
                for block in message
                    .get("content")
                    .and_then(|c| c.as_array())
                    .into_iter()
                    .flatten()
                {
                    if let (Some(id), Some(name)) = (
                        block.get("id").and_then(|v| v.as_str()),
                        block.get("name").and_then(|v| v.as_str()),
                    ) {
                        tool_names.insert(id.to_string(), name.to_string());
                    }
                }
            } else if entry.entry_type == "user" {
                for (id, lines) in ConversationSession::tool_result_error_lines(message) {
                    let tool = tool_names.get(&id).map(String::as_str);
                    if matches!(tool, Some("Read" | "Grep" | "Glob" | "NotebookRead")) {
                        continue;
                    }
                    records.push(IndexedMessage {
                        role: TOOL_ROLE.to_string(),
                        content: lines.join("\n"),
                    });
                }
            }
            if let Some((role, content)) = ConversationSession::entry_search_text(&entry) {
                records.push(IndexedMessage {
                    role: role.to_string(),
                    content,
                });
            }
        }
    }
    Ok((records, consumed))
}

fn read_meta(path: &Path) -> Option<IndexMeta> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn write_meta(path: &Path, meta: &IndexMeta) -> Result<()> {
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, serde_json::to_vec(meta)?)?;
    fs::rename(&tmp, path)?;
    Ok(())
}

fn read_records(path: &Path, records_len: u64) -> Result<Vec<IndexedMessage>> {
    let mut buf = Vec::new();
    File::open(path)?.take(records_len).read_to_end(&mut buf)?;
    anyhow::ensure!(buf.len() as u64 == records_len, "truncated search index");
    buf.split(|b| *b == b'\n')
        .filter(|l| !l.is_empty())
        .map(|l| serde_json::from_slice(l).context("corrupt search index record"))
        .collect()
}

fn encode_records(records: &[IndexedMessage]) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for record in records {
        serde_json::to_writer(&mut out, record)?;
        out.push(b'\n');
    }
    Ok(out)
}

fn write_records(path: &Path, records: &[IndexedMessage]) -> Result<u64> {
    let bytes = encode_records(records)?;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    fs::write(&tmp, &bytes)?;
    fs::rename(&tmp, path)?;
    Ok(bytes.len() as u64)
}

/// Append after the valid prefix, discarding any bytes from an interrupted append.
fn append_records(path: &Path, valid_len: u64, records: &[IndexedMessage]) -> Result<u64> {
    let bytes = encode_records(records)?;
    let file = fs::OpenOptions::new().write(true).open(path)?;
    file.set_len(valid_len)?;
    let mut file = file;
    file.seek(SeekFrom::Start(valid_len))?;
    file.write_all(&bytes)?;
    Ok(bytes.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::path::PathBuf;

    fn prefilter(keywords: &[&str]) -> KeywordPrefilter {
        let lower: Vec<String> = keywords.iter().map(|k| k.to_lowercase()).collect();
        KeywordPrefilter::new(&lower)
    }

    fn presence(keywords: &[&str], text: &str) -> KeywordPresence {
        prefilter(keywords)
            .presence_from_reader(Cursor::new(text.as_bytes().to_vec()))
            .unwrap()
    }

    #[test]
    fn prefilter_classifies_all_some_none_case_insensitively() {
        let line = r#"{"message":{"content":"Run DOUBAO_api.py 检索准确率"}}"#;
        assert_eq!(
            presence(&["doubao_api", "检索"], line),
            KeywordPresence::All
        );
        assert_eq!(
            presence(&["doubao_api", "缺失"], line),
            KeywordPresence::Some
        );
        assert_eq!(presence(&["缺失", "absent"], line), KeywordPresence::None);
    }

    #[test]
    fn prefilter_never_rejects_keywords_it_cannot_check_on_bytes() {
        // A quote is stored escaped in JSONL; a cased non-ASCII letter needs Unicode folding.
        assert_eq!(presence(&["say \"hi\""], "{}"), KeywordPresence::All);
        assert_eq!(presence(&["über"], r#"{"t":"ÜBER"}"#), KeywordPresence::All);
        assert_eq!(presence(&["über", "zzz"], "{}"), KeywordPresence::Some);
    }

    #[test]
    fn prefilter_finds_matches_straddling_chunk_boundaries() {
        let mut text = "x".repeat(CHUNK_SIZE - 3);
        text.push_str("needle-here");
        assert_eq!(presence(&["needle-here"], &text), KeywordPresence::All);

        let mut cjk = "a".repeat(CHUNK_SIZE - 4);
        cjk.push_str("准确率");
        assert_eq!(presence(&["准确率"], &cjk), KeywordPresence::All);
    }

    fn summary(id: &str, project: &str, cwd: Option<&str>) -> SessionSummary {
        SessionSummary {
            source: "claude".to_string(),
            session_id: id.to_string(),
            title: String::new(),
            project_name: project.to_string(),
            project_dir: PathBuf::new(),
            cwd: cwd.map(str::to_string),
            file_path: PathBuf::new(),
            message_count: 0,
            user_message_count: 0,
            assistant_message_count: 0,
            first_timestamp: None,
            last_activity: None,
            file_size: 0,
            has_custom_title: false,
            first_prompt_title: None,
        }
    }

    #[test]
    fn project_search_scope_includes_subdirectory_sessions() {
        let sessions = vec![
            summary("a", "ux-workspace", Some("/data/ux-workspace")),
            summary(
                "b",
                "ppt-optimization",
                Some("/data/ux-workspace/projects/ppt-optimization"),
            ),
            summary("c", "ux-workspace-old", Some("/data/ux-workspace-old")),
            summary("d", "other", Some("/data/other")),
            summary("e", "UX-Workspace", None),
            summary("w", "ux-workspace", Some(r"C:\work\ux-workspace")),
            summary("ws", "sub", Some(r"C:\work\ux-workspace\sub")),
        ];
        let scope = ProjectSearchScope::new(&sessions, "ux-workspace", None);
        let hits: Vec<_> = sessions
            .iter()
            .filter(|s| scope.contains(s))
            .map(|s| s.session_id.as_str())
            .collect();
        // A sibling sharing the name prefix and unrelated projects stay out;
        // Windows cwds are split on backslashes.
        assert_eq!(hits, vec!["a", "b", "e", "w", "ws"]);
    }

    #[test]
    fn project_search_scope_never_roots_at_home_or_above() {
        let sessions = vec![
            summary("home", "mini", Some("/Users/mini")),
            summary("nested", "work", Some("/Users/mini/work")),
        ];
        let scope = ProjectSearchScope::new(&sessions, "mini", Some(Path::new("/Users/mini")));
        assert!(scope.contains(&sessions[0]));
        assert!(!scope.contains(&sessions[1]));

        let without_home = ProjectSearchScope::new(&sessions, "mini", None);
        assert!(without_home.contains(&sessions[1]));
    }

    #[test]
    fn detect_current_project_prefers_session_then_deepest_cwd_then_basename() {
        let sessions = vec![
            summary("s-root", "Projects", Some("/work/Projects")),
            summary("s-app", "app", Some("/work/Projects/app")),
            summary("s-other", "other", Some("/elsewhere/other")),
        ];

        assert_eq!(
            detect_current_project(
                &sessions,
                Some("s-other"),
                Some(Path::new("/work/Projects/app"))
            ),
            Some("other".to_string())
        );
        assert_eq!(
            detect_current_project(&sessions, None, Some(Path::new("/work/Projects/app/src"))),
            Some("app".to_string())
        );
        assert_eq!(
            detect_current_project(
                &sessions,
                Some("missing"),
                Some(Path::new("/work/Projects/lib"))
            ),
            Some("Projects".to_string())
        );
        assert_eq!(
            detect_current_project(&sessions, None, Some(Path::new("/tmp/other"))),
            Some("other".to_string())
        );
        assert_eq!(
            detect_current_project(&sessions, None, Some(Path::new("/tmp/x"))),
            None
        );
    }

    fn claude_line(kind: &str, text: &str) -> String {
        format!(
            r#"{{"type":"{kind}","sessionId":"s","message":{{"role":"{kind}","content":[{{"type":"text","text":"{text}"}}]}}}}"#
        ) + "\n"
    }

    #[test]
    fn text_index_builds_then_appends_incrementally() {
        let temp = tempfile::tempdir().unwrap();
        let index = SearchTextIndex::open(temp.path()).unwrap();
        let source = temp.path().join("s.jsonl");
        fs::write(&source, claude_line("user", "first question")).unwrap();

        let first = index.claude_messages(&source).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].content, "first question");

        // Append a full line plus a partial line still being written.
        let mut f = fs::OpenOptions::new().append(true).open(&source).unwrap();
        f.write_all(claude_line("assistant", "an answer").as_bytes())
            .unwrap();
        f.write_all(br#"{"type":"user","mess"#).unwrap();
        drop(f);

        let second = index.claude_messages(&source).unwrap();
        assert_eq!(
            second
                .iter()
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>(),
            vec!["first question", "an answer"]
        );

        // Finishing the partial line is picked up on the next call, nothing duplicated.
        let mut f = fs::OpenOptions::new().append(true).open(&source).unwrap();
        f.write_all(br#"age":{"role":"user","content":"third"}}"#)
            .unwrap();
        f.write_all(b"\n").unwrap();
        drop(f);
        let third = index.claude_messages(&source).unwrap();
        assert_eq!(
            third.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            vec!["first question", "an answer", "third"]
        );
    }

    #[test]
    fn text_index_rebuilds_when_source_is_rewritten() {
        let temp = tempfile::tempdir().unwrap();
        let index = SearchTextIndex::open(temp.path()).unwrap();
        let source = temp.path().join("s.jsonl");
        fs::write(&source, claude_line("user", "old text")).unwrap();
        index.claude_messages(&source).unwrap();

        // Same-or-longer rewrite with a different head must not be treated as an append.
        fs::write(
            &source,
            claude_line("user", "new text!") + &claude_line("user", "more"),
        )
        .unwrap();
        let msgs = index.claude_messages(&source).unwrap();
        assert_eq!(
            msgs.iter().map(|m| m.content.as_str()).collect::<Vec<_>>(),
            vec!["new text!", "more"]
        );
    }

    #[test]
    fn text_index_excludes_tool_output_and_keeps_tool_input() {
        let temp = tempfile::tempdir().unwrap();
        let index = SearchTextIndex::open(temp.path()).unwrap();
        let source = temp.path().join("s.jsonl");
        let lines = [
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"t","name":"Bash","input":{"command":"python3 release.py push"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"BIG OUTPUT"}]}}"#,
        ];
        fs::write(&source, lines.join("\n") + "\n").unwrap();
        let msgs = index.claude_messages(&source).unwrap();
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].content, "[Bash] python3 release.py push");
    }

    #[test]
    fn text_index_keeps_error_lines_of_commands_but_not_of_file_reads() {
        let temp = tempfile::tempdir().unwrap();
        let index = SearchTextIndex::open(temp.path()).unwrap();
        let source = temp.path().join("s.jsonl");
        let lines = [
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","id":"b","name":"Bash","input":{"command":"make"}},{"type":"tool_use","id":"r","name":"Read","input":{"file_path":"/x.rs"}}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"b","content":"building\nfatal: zebra-checksum mismatch"},{"type":"tool_result","tool_use_id":"r","content":"fn handle_error() -> Error {}"}]}}"#,
        ];
        fs::write(&source, lines.join("\n") + "\n").unwrap();
        let msgs = index.claude_messages(&source).unwrap();
        let tool: Vec<&str> = msgs
            .iter()
            .filter(|m| m.role == TOOL_ROLE)
            .map(|m| m.content.as_str())
            .collect();
        assert_eq!(tool, vec!["fatal: zebra-checksum mismatch"]);
    }

    #[test]
    fn text_index_retain_sources_drops_orphans() {
        let temp = tempfile::tempdir().unwrap();
        let index = SearchTextIndex::open(temp.path()).unwrap();
        let keep = temp.path().join("keep.jsonl");
        let gone = temp.path().join("gone.jsonl");
        fs::write(&keep, claude_line("user", "a")).unwrap();
        fs::write(&gone, claude_line("user", "b")).unwrap();
        index.claude_messages(&keep).unwrap();
        index.claude_messages(&gone).unwrap();

        assert_eq!(index.retain_sources(&[keep.as_path()]).unwrap(), 1);
        let left: Vec<_> = fs::read_dir(temp.path().join("search-index"))
            .unwrap()
            .flatten()
            .collect();
        assert_eq!(left.len(), 2, "keep's meta + records remain");
    }
}
