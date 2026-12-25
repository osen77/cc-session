//! `ccs session search`: keyword search over session messages, tool inputs and tool
//! output, ranking, and the no-match fallback. Display extraction and session scanning
//! stay in the parent module.

use super::*;

#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct SearchMatch {
    pub(super) role: String,
    pub(super) snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(super) enum MatchMode {
    #[default]
    And, // 0 — sorted first
    Or, // 1 — sorted after AND
}

/// Where a session's evidence came from. Message evidence ranks first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub(super) enum MatchSource {
    /// User/assistant text or tool inputs (commands, paths).
    #[default]
    Content,
    /// Only tool outputs matched.
    ToolOutput,
}

#[derive(Debug, Clone)]
pub(super) struct SessionSearchResult {
    pub(super) summary: SessionSummary,
    pub(super) matches: Vec<SearchMatch>,
    pub(super) score: f64,
    pub(super) match_mode: MatchMode,
    pub(super) match_source: MatchSource,
    /// The caller's own running session (demoted: its content is already in context).
    pub(super) current: bool,
    /// Smallest extra gap (in chars) between the keywords within a single message.
    /// `Some(0)` means the keywords appear adjacent ("AB" for a query of "A B").
    /// `None` for OR results, where not every keyword is present.
    pub(super) best_gap: Option<usize>,
    /// How many of the keywords occur anywhere in the session, its title included. A
    /// partial result can still hold every keyword, only never in one message.
    pub(super) keywords_matched: usize,
}

#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct MemoryMatch {
    pub(super) snippet: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct MemorySearchResult {
    pub(super) project: String,
    pub(super) file: String,
    pub(super) matches: Vec<MemoryMatch>,
    #[serde(skip)]
    pub(super) match_mode: MatchMode,
}

#[derive(Debug, Clone)]
pub(super) struct MemorySearchRoot {
    pub(super) project: String,
    pub(super) dir_path: PathBuf,
    pub(super) source: String,
}

/// Search memory files (*.md) in project memory directories
pub(super) fn search_memory_files(
    roots: &[MemorySearchRoot],
    keywords: &[&str],
    context_chars: usize,
) -> Vec<MemorySearchResult> {
    let keywords_lower: Vec<String> = keywords.iter().map(|k| k.to_lowercase()).collect();
    let multi_keyword = keywords_lower.len() > 1;
    let mut results = Vec::new();

    for root in roots {
        if validate_directory_root(&root.dir_path).is_err() {
            continue;
        }
        let memory_relative = Path::new(memory_dir_name_for_source(&root.source));
        let Ok(memory_dir) = safe_join_within_root(&root.dir_path, memory_relative) else {
            continue;
        };
        let Ok(metadata) = fs::symlink_metadata(&memory_dir) else {
            continue;
        };
        if metadata.file_type().is_symlink()
            || !metadata.is_dir()
            || validate_directory_candidate(&root.dir_path, &memory_dir).is_err()
        {
            continue;
        }

        let Ok(entries) = fs::read_dir(&memory_dir) else {
            continue;
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.file_type().is_symlink()
                || !metadata.is_file()
                || validate_regular_candidate(&memory_dir, &path).is_err()
            {
                continue;
            }

            let Ok(content) = fs::read_to_string(&path) else {
                continue;
            };

            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("unknown");

            let mut and_matches = Vec::new();
            let mut or_matches = Vec::new();

            for line in content.lines() {
                let line_lower = line.to_lowercase();
                let matched: Vec<&String> = keywords_lower
                    .iter()
                    .filter(|kw| line_lower.contains(kw.as_str()))
                    .collect();

                if matched.is_empty() {
                    continue;
                }

                let snippet = extract_match_snippet(line, matched[0], context_chars);
                let m = MemoryMatch { snippet };

                if matched.len() == keywords_lower.len() {
                    and_matches.push(m);
                } else if multi_keyword {
                    or_matches.push(m);
                }
            }

            let file_label = format!("{}/{}", memory_dir_name_for_source(&root.source), file_name);

            if !and_matches.is_empty() {
                results.push(MemorySearchResult {
                    project: root.project.clone(),
                    file: file_label.clone(),
                    matches: and_matches,
                    match_mode: MatchMode::And,
                });
            }
            if !or_matches.is_empty() {
                results.push(MemorySearchResult {
                    project: root.project.clone(),
                    file: file_label,
                    matches: or_matches,
                    match_mode: MatchMode::Or,
                });
            }
        }
    }

    // Sort: AND first
    results.sort_by(|a, b| a.match_mode.cmp(&b.match_mode));

    results
}

pub(super) fn memory_search_roots_from_sessions(
    sessions: &[SessionSummary],
) -> Vec<MemorySearchRoot> {
    let mut seen = std::collections::HashSet::new();
    let mut roots = Vec::new();

    for session in sessions {
        if session.project_dir.as_os_str().is_empty() {
            continue;
        }

        let key = (
            session.source.clone(),
            session.project_name.clone(),
            session.project_dir.clone(),
        );
        if !seen.insert(key) {
            continue;
        }

        roots.push(MemorySearchRoot {
            project: session.project_name.clone(),
            dir_path: session.project_dir.clone(),
            source: session.source.clone(),
        });
    }

    roots
}

/// Upper bound on matches collected per session, also the normalizer for match counts.
pub(super) const MAX_MATCHES_PER_SESSION: usize = 20;

fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{ac00}'..='\u{d7af}' | '\u{f900}'..='\u{faff}')
}

/// Split a keyword where CJK text meets Latin letters or digits: whether people put a
/// space there is a matter of taste, so 「Figma导出」 has to find 「Figma 导出」 too.
/// Adjacent hits still rank first by proximity. A keyword that would leave a one-character
/// piece (「第3章」) stays whole, since such a piece matches almost everything.
fn split_mixed_scripts(keyword: &str) -> Vec<String> {
    let mut pieces = vec![String::new()];
    let mut previous: Option<char> = None;
    for c in keyword.chars() {
        let boundary = previous.is_some_and(|p| {
            (is_cjk(p) && c.is_ascii_alphanumeric()) || (p.is_ascii_alphanumeric() && is_cjk(c))
        });
        if boundary {
            pieces.push(String::new());
        }
        if let Some(piece) = pieces.last_mut() {
            piece.push(c);
        }
        previous = Some(c);
    }
    if pieces.iter().any(|piece| piece.chars().count() < 2) {
        return vec![keyword.to_string()];
    }
    pieces
}

/// Split raw CLI keywords on Unicode whitespace so `search "A B"` and `search A B`
/// behave identically, and where scripts meet. With `phrase`, the whole query stays a
/// single keyword.
pub(super) fn normalize_keywords(raw: &[&str], phrase: bool) -> Vec<String> {
    if phrase {
        let joined = raw.join(" ").trim().to_string();
        return if joined.is_empty() {
            Vec::new()
        } else {
            vec![joined]
        };
    }

    raw.iter()
        .flat_map(|k| k.split_whitespace())
        .flat_map(split_mixed_scripts)
        .collect()
}

/// Smallest window covering every keyword, expressed as the extra chars between them
/// (`gap`) plus the window start. `gap == 0` means the keywords are adjacent.
/// Returns `None` when any keyword is absent.
///
/// Overlapping keywords saturate to `gap == 0`, which matches the intent — they are
/// as close as text can get.
pub(super) fn min_cover_gap(haystack: &[char], keywords: &[Vec<char>]) -> Option<(usize, usize)> {
    const MAX_POSITIONS_PER_KEYWORD: usize = 64;

    if keywords.is_empty() {
        return None;
    }

    // (char position, keyword index), capped per keyword to bound the scan.
    let mut occurrences: Vec<(usize, usize)> = Vec::new();
    for (idx, keyword) in keywords.iter().enumerate() {
        let mut found = 0;
        let mut from = 0;
        while found < MAX_POSITIONS_PER_KEYWORD {
            let Some(rel) = find_char_pos(&haystack[from..], keyword) else {
                break;
            };
            let pos = from + rel;
            occurrences.push((pos, idx));
            found += 1;
            from = pos + 1;
        }
        if found == 0 {
            return None;
        }
    }
    occurrences.sort_unstable();

    let total_len: usize = keywords.iter().map(|k| k.len()).sum();
    let needed = keywords.len();
    let mut counts = vec![0usize; needed];
    let mut covered = 0;
    let mut best: Option<(usize, usize)> = None;
    let mut left = 0;

    for right in 0..occurrences.len() {
        let (_, right_idx) = occurrences[right];
        counts[right_idx] += 1;
        if counts[right_idx] == 1 {
            covered += 1;
        }

        while covered == needed {
            let start = occurrences[left].0;
            let end = occurrences[right].0 + keywords[right_idx].len();
            let gap = end.saturating_sub(start).saturating_sub(total_len);
            if best.is_none_or(|(best_gap, _)| gap < best_gap) {
                best = Some((gap, start));
            }

            let (_, left_idx) = occurrences[left];
            counts[left_idx] -= 1;
            if counts[left_idx] == 0 {
                covered -= 1;
            }
            left += 1;
        }
    }

    best
}

/// Keyword proximity in `[0, 1]`: adjacent keywords score 1.0, distant ones decay.
pub(super) fn proximity_score(best_gap: Option<usize>) -> f64 {
    match best_gap {
        Some(gap) => 1.0 / (1.0 + gap as f64),
        None => 0.0,
    }
}

/// Blend recency, match volume and keyword proximity into one comparable score.
/// Every term is normalized to `[0, 1]` so the weights actually mean something.
pub(super) fn relevance_score(
    recency_score: f64,
    match_count: usize,
    best_gap: Option<usize>,
) -> f64 {
    let match_norm =
        ((match_count as f64).ln_1p() / (MAX_MATCHES_PER_SESSION as f64).ln_1p()).min(1.0);
    recency_score * 0.45 + match_norm * 0.25 + proximity_score(best_gap) * 0.30
}

/// Search sessions across projects (both user and assistant messages).
/// With multiple keywords, collects AND matches (all keywords present)
/// and OR matches (any keyword present), sorted with AND results first.
pub(super) fn search_sessions_full(
    sessions: &[SessionSummary],
    keywords: &[&str],
    context_chars: usize,
    user_only: bool,
) -> Vec<SessionSearchResult> {
    search_sessions_full_with_agy_db(
        sessions,
        keywords,
        context_chars,
        user_only,
        false,
        None,
        ToolOutputScope::None,
    )
}

/// One text that holds at least one keyword.
pub(super) struct TextHit {
    pub(super) found: SearchMatch,
    /// Keyword gap, for AND hits only.
    pub(super) gap: Option<usize>,
    /// Indices of the keywords it holds.
    pub(super) keywords: Vec<usize>,
}

/// Lowercased query shared by every per-session scan.
pub(super) struct SearchQuery {
    pub(super) keywords_lower: Vec<String>,
    pub(super) keywords_chars: Vec<Vec<char>>,
    pub(super) context_chars: usize,
    pub(super) user_only: bool,
}

impl SearchQuery {
    pub(super) fn new(keywords: &[&str], context_chars: usize, user_only: bool) -> Self {
        let keywords_lower: Vec<String> = keywords.iter().map(|k| k.to_lowercase()).collect();
        let keywords_chars = keywords_lower.iter().map(|k| k.chars().collect()).collect();
        Self {
            keywords_lower,
            keywords_chars,
            context_chars,
            user_only,
        }
    }

    pub(super) fn multi_keyword(&self) -> bool {
        self.keywords_lower.len() > 1
    }

    /// Match one text.
    pub(super) fn match_text(&self, text: &str, role: &str) -> Option<TextHit> {
        // Cheap byte-level pre-filter; char work only happens on a hit.
        let text_lower = text.to_lowercase();
        let matched_idx: Vec<usize> = self
            .keywords_lower
            .iter()
            .enumerate()
            .filter(|(_, kw)| text_lower.contains(kw.as_str()))
            .map(|(idx, _)| idx)
            .collect();
        if matched_idx.is_empty() {
            return None;
        }
        let lower_chars: Vec<char> = text_lower.chars().collect();
        if matched_idx.len() == self.keywords_lower.len() {
            // Center the snippet on the tightest window covering every keyword.
            let (gap, start) = min_cover_gap(&lower_chars, &self.keywords_chars).unwrap_or((0, 0));
            let snippet = extract_snippet_at(text, start, self.context_chars);
            Some(TextHit {
                found: SearchMatch {
                    role: role.to_string(),
                    snippet,
                },
                gap: Some(gap),
                keywords: matched_idx,
            })
        } else if self.multi_keyword() {
            let first = matched_idx[0];
            let pos = find_char_pos(&lower_chars, &self.keywords_chars[first]).unwrap_or(0);
            Some(TextHit {
                found: SearchMatch {
                    role: role.to_string(),
                    snippet: extract_snippet_at(text, pos, self.context_chars),
                },
                gap: None,
                keywords: matched_idx,
            })
        } else {
            None
        }
    }
}

/// Matches of one kind (AND or OR) found in one session.
#[derive(Default)]
pub(super) struct MatchBucket {
    pub(super) matches: Vec<SearchMatch>,
    pub(super) best_gap: Option<usize>,
}

impl MatchBucket {
    /// Record a match; the gap always counts toward proximity, the snippet only while
    /// the bucket has room.
    pub(super) fn push(&mut self, m: SearchMatch, gap: Option<usize>) {
        if let Some(gap) = gap {
            self.best_gap = Some(self.best_gap.map_or(gap, |current| current.min(gap)));
        }
        if !self.is_full() {
            self.matches.push(m);
        }
    }

    pub(super) fn is_full(&self) -> bool {
        self.matches.len() >= MAX_MATCHES_PER_SESSION
    }
}

/// Which sessions get the slow raw-file pass that also matches tool outputs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolOutputScope<'a> {
    /// Messages and tool inputs only.
    None,
    /// Tool outputs of sessions from this project.
    Project(&'a str),
    /// Tool outputs of every session.
    All,
}

impl ToolOutputScope<'_> {
    pub(super) fn covers(&self, session: &SessionSummary) -> bool {
        match self {
            Self::None => false,
            Self::Project(p) => session.project_name == *p,
            Self::All => true,
        }
    }
}

/// Searchable messages of a session: from the text index when possible, otherwise
/// parsed directly. Agy sessions share one SQLite file, so they are never indexed.
pub(super) fn searchable_messages(
    session: &SessionSummary,
    index: Option<&crate::session_search::SearchTextIndex>,
) -> Vec<crate::session_search::IndexedMessage> {
    use crate::session_search::IndexedMessage;
    let direct = || {
        collect_display_messages_for_summary_mode(session, ContentMode::Full)
            .into_iter()
            .map(|m| IndexedMessage {
                role: m.role,
                content: m.content,
            })
            .collect::<Vec<_>>()
    };
    let Some(index) = index.filter(|_| session.source != "agy") else {
        return direct();
    };
    let indexed = if session.source == "claude" {
        index.claude_messages(&session.file_path)
    } else {
        index.messages_with(&session.file_path, direct)
    };
    indexed.unwrap_or_else(|e| {
        log::debug!("search index unavailable for {}: {e:#}", session.session_id);
        direct()
    })
}

/// Turn AND/OR buckets of one session into results.
pub(super) fn bucket_results(
    session: &SessionSummary,
    and_bucket: MatchBucket,
    or_bucket: MatchBucket,
    source: MatchSource,
    keywords_matched: usize,
) -> Vec<SessionSearchResult> {
    let recency_score = calculate_recency_score(session.last_activity.as_deref());
    let mut results = Vec::new();
    if !and_bucket.matches.is_empty() {
        results.push(SessionSearchResult {
            summary: session.clone(),
            score: relevance_score(recency_score, and_bucket.matches.len(), and_bucket.best_gap),
            matches: and_bucket.matches,
            match_mode: MatchMode::And,
            match_source: source,
            best_gap: and_bucket.best_gap,
            keywords_matched,
            current: false,
        });
    }
    if !or_bucket.matches.is_empty() {
        results.push(SessionSearchResult {
            summary: session.clone(),
            score: relevance_score(recency_score, or_bucket.matches.len(), None),
            matches: or_bucket.matches,
            match_mode: MatchMode::Or,
            match_source: source,
            best_gap: None,
            keywords_matched,
            current: false,
        });
    }
    results
}

/// Score bonus when the title alone holds every keyword: a title says what the whole
/// session is about, a message only what it touched on.
pub(super) const TITLE_BONUS: f64 = 0.35;

/// Match the title, message text and tool inputs of one session.
pub(super) fn search_session_messages(
    session: &SessionSummary,
    query: &SearchQuery,
    index: Option<&crate::session_search::SearchTextIndex>,
) -> Vec<SessionSearchResult> {
    // [message AND, message OR, tool-output AND, tool-output OR]
    let mut buckets: [MatchBucket; 4] = Default::default();
    let mut seen: HashSet<usize> = HashSet::new();
    for message in searchable_messages(session, index) {
        // Only a full set of message AND matches ends the scan early: partial matches of
        // common words must not hide a full match further down the session.
        if buckets[0].is_full() {
            break;
        }
        if query.user_only && message.role != "user" {
            continue;
        }
        if let Some(hit) = query.match_text(&message.content, &message.role) {
            let tool = usize::from(message.role == crate::session_search::TOOL_ROLE) * 2;
            let slot = tool + usize::from(hit.gap.is_none());
            seen.extend(hit.keywords);
            buckets[slot].push(hit.found, hit.gap);
        }
    }
    // Read last, so its snippet only stands in where no message has one to show.
    let title = query.match_text(&session.title, "title");
    let titled = title.as_ref().is_some_and(|hit| hit.gap.is_some());
    if let Some(hit) = title {
        seen.extend(hit.keywords);
        let bucket = &mut buckets[usize::from(hit.gap.is_none())];
        // Most titles are taken from a message: counting both would report one hit twice.
        if bucket.matches.is_empty() {
            bucket.push(hit.found, hit.gap);
        }
    }
    let [content_and, content_or, tool_and, tool_or] = buckets;
    // Message evidence wins; error lines from tool output only stand in when a session
    // has no message match of that kind.
    let mut results = Vec::new();
    for (content, tool, mode) in [
        (content_and, tool_and, MatchMode::And),
        (content_or, tool_or, MatchMode::Or),
    ] {
        let (bucket, source) = if !content.matches.is_empty() {
            (content, MatchSource::Content)
        } else {
            (tool, MatchSource::ToolOutput)
        };
        let (and_bucket, or_bucket) = match mode {
            MatchMode::And => (bucket, MatchBucket::default()),
            MatchMode::Or => (MatchBucket::default(), bucket),
        };
        results.extend(bucket_results(
            session,
            and_bucket,
            or_bucket,
            source,
            seen.len(),
        ));
    }
    if titled {
        for result in &mut results {
            if result.match_mode == MatchMode::And {
                result.score += TITLE_BONUS;
            }
        }
    }
    results
}

/// Match only the tool outputs of one session (raw parse; slow, so prefiltered).
pub(super) fn search_session_tool_output(
    session: &SessionSummary,
    query: &SearchQuery,
) -> Vec<SessionSearchResult> {
    let mut and_bucket = MatchBucket::default();
    let mut or_bucket = MatchBucket::default();
    let mut seen: HashSet<usize> = HashSet::new();
    for message in collect_display_messages_for_summary_mode(session, ContentMode::Search) {
        if and_bucket.is_full() {
            break;
        }
        let Some(output) = message.tool_output.as_deref() else {
            continue;
        };
        if let Some(hit) = query.match_text(output, "tool") {
            seen.extend(hit.keywords);
            if hit.gap.is_some() {
                and_bucket.push(hit.found, hit.gap);
            } else {
                or_bucket.push(hit.found, None);
            }
        }
    }
    bucket_results(
        session,
        and_bucket,
        or_bucket,
        MatchSource::ToolOutput,
        seen.len(),
    )
}

pub(super) fn search_sessions_full_with_agy_db(
    sessions: &[SessionSummary],
    keywords: &[&str],
    context_chars: usize,
    user_only: bool,
    phrase: bool,
    agy_db_path: Option<&Path>,
    tool_output_scope: ToolOutputScope<'_>,
) -> Vec<SessionSearchResult> {
    use crate::session_search::{KeywordPrefilter, KeywordPresence, SearchTextIndex};
    use rayon::prelude::*;

    let query = SearchQuery::new(keywords, context_chars, user_only);
    let agy_prefilter = agy_db_path.and_then(|db| {
        sessions
            .iter()
            .any(|s| s.source == "agy")
            .then(|| fts_prefilter_candidates(db, keywords, user_only, phrase))
            .flatten()
    });
    let index = ConfigManager::config_dir()
        .and_then(|dir| SearchTextIndex::open(&dir))
        .map_err(|e| log::debug!("search index disabled: {e:#}"))
        .ok();

    // Pass 1: message text and tool inputs, read from the text index.
    let mut results: Vec<SessionSearchResult> = sessions
        .par_iter()
        .filter(|session| {
            session.source != "agy"
                || agy_prefilter.as_ref().is_none_or(|prefilter| {
                    prefilter.should_scan_session(&session.session_id, &session.file_path)
                        || query.match_text(&session.title, "title").is_some()
                })
        })
        .flat_map_iter(|session| search_session_messages(session, &query, index.as_ref()))
        .collect();

    // Pass 2: tool outputs, only where asked. A session already AND-matched by its
    // messages gains nothing here; OR-only sessions are still scanned, because common
    // words make almost every session a partial message match.
    if tool_output_scope != ToolOutputScope::None && !user_only {
        let matched: HashSet<(&str, &str)> = results
            .iter()
            .filter(|r| r.match_mode == MatchMode::And)
            .map(|r| (r.summary.source.as_str(), r.summary.session_id.as_str()))
            .collect();
        let byte_prefilter = KeywordPrefilter::new(&query.keywords_lower);
        let multi = query.multi_keyword();
        let deep: Vec<SessionSearchResult> = sessions
            .par_iter()
            .filter(|s| s.source != "agy" && tool_output_scope.covers(s))
            .filter(|s| !matched.contains(&(s.source.as_str(), s.session_id.as_str())))
            .filter(|s| {
                match byte_prefilter
                    .presence(&s.file_path)
                    .unwrap_or(KeywordPresence::All)
                {
                    KeywordPresence::All => true,
                    KeywordPresence::Some => multi,
                    KeywordPresence::None => false,
                }
            })
            .flat_map_iter(|session| search_session_tool_output(session, &query))
            .collect();
        results.extend(deep);
    }

    sort_search_results(&mut results);
    results
}

/// Sort order: AND before OR, more keywords before fewer, message evidence before tool-output-only evidence, the
/// caller's own running session last, then by score.
pub(super) fn sort_search_results(results: &mut [SessionSearchResult]) {
    results.sort_by(|a, b| {
        a.match_mode
            .cmp(&b.match_mode)
            .then_with(|| b.keywords_matched.cmp(&a.keywords_matched))
            .then_with(|| a.match_source.cmp(&b.match_source))
            .then_with(|| a.current.cmp(&b.current))
            .then_with(|| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
    });
}

/// Score bonus for sessions from the project the caller is working in.
pub(super) const SAME_PROJECT_BONUS: f64 = 0.15;

/// Apply caller context: boost the current project, demote the running session.
pub(super) fn apply_search_context(
    results: &mut [SessionSearchResult],
    current_session_id: Option<&str>,
    current_project: Option<&str>,
) {
    for result in results.iter_mut() {
        if current_project.is_some_and(|p| result.summary.project_name == p) {
            result.score += SAME_PROJECT_BONUS;
        }
        if current_session_id.is_some_and(|id| result.summary.session_id == id) {
            result.current = true;
        }
    }
    sort_search_results(results);
}

/// Matches printed per session; `match_count` still reports the full count.
pub(super) const SHOWN_MATCHES_PER_SESSION: usize = 3;

/// Recent sessions listed when a search finds nothing.
pub(super) const FALLBACK_RECENT_SESSIONS: usize = 5;

/// Recent sessions of the caller's project, shown when a search finds nothing so the
/// caller still gets the nearest context instead of an empty answer.
#[derive(Debug, Clone, serde::Serialize)]
pub(super) struct SearchFallbackSession {
    pub(super) source: String,
    pub(super) session_id: String,
    pub(super) project: String,
    pub(super) title: String,
    pub(super) last_activity: Option<String>,
    pub(super) message_count: usize,
    pub(super) recent_messages: Vec<String>,
}

pub(super) fn build_search_fallback(
    sessions: &[SessionSummary],
    project: Option<&str>,
    current_session_id: Option<&str>,
) -> Vec<SearchFallbackSession> {
    let mut candidates: Vec<&SessionSummary> = sessions
        .iter()
        .filter(|s| project.is_none_or(|p| s.project_name == p))
        .filter(|s| current_session_id.is_none_or(|id| s.session_id != id))
        .collect();
    candidates.sort_by(|a, b| {
        (&b.last_activity, &a.session_id).cmp(&(&a.last_activity, &b.session_id))
    });
    candidates
        .into_iter()
        .take(FALLBACK_RECENT_SESSIONS)
        .map(|s| SearchFallbackSession {
            source: s.source.clone(),
            session_id: s.session_id.clone(),
            project: s.project_name.clone(),
            title: s.display_title(60),
            last_activity: s.last_activity.clone(),
            message_count: s.message_count,
            recent_messages: extract_recent_messages_for_summary(s, 3, 10),
        })
        .collect()
}

/// Advice for an empty result, or `None` when there is nothing specific to suggest.
pub(super) fn search_zero_hint(
    keywords: &[&str],
    phrase: bool,
    english: bool,
) -> Option<&'static str> {
    let long_cjk = keywords.iter().any(|k| {
        k.chars()
            .filter(|c| ('\u{4e00}'..='\u{9fff}').contains(c))
            .count()
            >= 4
    });
    if long_cjk {
        Some(if english {
            "Chinese text is matched literally: split long terms into 2-3 character words, e.g. 「检索准确率」→「检索 准确」"
        } else {
            "中文按字面子串匹配：把长词拆成 2-3 字的多个词再搜，例如「检索准确率」→「检索 准确」"
        })
    } else if phrase || keywords.len() > 1 {
        Some(if english {
            "Try fewer keywords, or drop --phrase"
        } else {
            "减少关键词或去掉 --phrase 再试"
        })
    } else {
        None
    }
}

/// Handle `ccs session search` command
#[allow(clippy::too_many_arguments)]
pub fn handle_session_search(
    keywords: &[&str],
    project_filter: Option<&str>,
    since: Option<&str>,
    context_chars: usize,
    limit: usize,
    user_only: bool,
    json_output: bool,
    active_only: bool,
    source: SessionSourceFilter,
    phrase: bool,
    deep: bool,
    include_ignored: bool,
    include_recycled: bool,
) -> Result<()> {
    // Split on whitespace so a quoted "A B" behaves like two AND-matched keywords.
    let normalized = normalize_keywords(keywords, phrase);
    if normalized.is_empty() {
        anyhow::bail!(tr!(
            "请至少输入一个关键词",
            "Search requires at least one keyword"
        ));
    }
    let keywords: Vec<&str> = normalized.iter().map(|k| k.as_str()).collect();
    let keywords = keywords.as_slice();
    let query_display = keywords.join(" ");
    let limit = limit.max(1);

    // 1. Parse time filter
    let cutoff = if let Some(since_str) = since {
        Some(parse_duration_filter(since_str)?)
    } else {
        None
    };

    // 2. Scan sessions and derive project memory roots from the selected source.
    let SessionScanResult {
        summaries: mut all_sessions,
        mut diagnostics,
        visibility,
        ..
    } = scan_all_session_summaries_with_report_mode(
        None,
        source,
        MaintenanceScanMode::ObserveOnly,
    )?;
    if !json_output {
        emit_scan_warning(&diagnostics);
    }
    all_sessions = assemble_query_summaries(
        all_sessions,
        &visibility,
        source,
        None,
        true,
        !active_only,
        active_only,
    )?;
    // `-p` covers the project plus sessions run in its subdirectories, which ccs
    // names after the deeper folder.
    if let Some(project) = project_filter {
        let scope = crate::session_search::ProjectSearchScope::new(
            &all_sessions,
            project,
            dirs::home_dir().as_deref(),
        );
        all_sessions.retain(|session| scope.contains(session));
    }
    // Projects hidden by `ccs session ignore`. They leave the results, memory files and
    // fallback, but stay known: project detection and index cleanup still need them.
    let home = dirs::home_dir();
    let ignore = FilterConfig::load()
        .map_err(|e| log::warn!("ignore list unavailable, searching everything: {e:#}"))
        .map(|config| config.session_search.ignore)
        .unwrap_or_default();
    let ignore_rules = crate::session_ignore::IgnoreRules::new(&ignore, home.as_deref());
    let search_started = Instant::now();

    // Caller context: the agent's own running session and the project it works in.
    let current_session_id = std::env::var("CLAUDE_CODE_SESSION_ID")
        .ok()
        .filter(|id| !id.is_empty());
    let current_project = match project_filter {
        Some(project) => all_sessions
            .iter()
            .find(|s| s.project_name.eq_ignore_ascii_case(project.trim()))
            .or(all_sessions.first())
            .map(|s| s.project_name.clone()),
        None => crate::session_search::detect_current_project(
            &all_sessions,
            current_session_id.as_deref(),
            std::env::current_dir().ok().as_deref(),
        ),
    };

    let crate::session_ignore::ScopedSessions {
        searchable: all_sessions,
        ignored: ignored_sessions,
    } = crate::session_ignore::split_ignored(
        all_sessions,
        &ignore_rules,
        project_filter.is_some(),
        include_ignored,
    );

    let memory_roots = memory_search_roots_from_sessions(&all_sessions);

    // 3. Search memory files (no time filter - memory is persistent knowledge)
    let memory_results = search_memory_files(&memory_roots, keywords, context_chars);

    // 4. Apply time filter (the fallback below still sees the unfiltered list).
    let mut searchable = all_sessions.clone();
    if let Some(ref cutoff_dt) = cutoff {
        searchable.retain(|session| {
            if let Some(ref ts) = session.last_activity {
                if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts) {
                    return dt.with_timezone(&chrono::Utc) >= *cutoff_dt;
                }
            }
            false
        });
    }

    // 5. Search sessions: messages + tool inputs from the text index; tool outputs on
    //    --deep, or automatically for the caller's project when nothing else matched.
    let agy_db = agy_home_dir().ok().map(|root| agy_db_path(&root));
    let mut tool_output_scope = if deep {
        ToolOutputScope::All
    } else {
        ToolOutputScope::None
    };
    let mut session_results = search_sessions_full_with_agy_db(
        &searchable,
        keywords,
        context_chars,
        user_only,
        phrase,
        agy_db.as_deref(),
        tool_output_scope,
    );
    let has_full_match =
        |results: &[SessionSearchResult]| results.iter().any(|r| r.match_mode == MatchMode::And);
    if !has_full_match(&session_results) && !deep && !user_only {
        if let Some(project) = current_project.as_deref() {
            tool_output_scope = ToolOutputScope::Project(project);
            session_results = search_sessions_full_with_agy_db(
                &searchable,
                keywords,
                context_chars,
                user_only,
                phrase,
                agy_db.as_deref(),
                tool_output_scope,
            );
        }
    }
    apply_search_context(
        &mut session_results,
        current_session_id.as_deref(),
        current_project.as_deref(),
    );

    // Drop index entries of sessions that no longer exist. Only safe when this search
    // saw every session of every source through a clean scan.
    if project_filter.is_none()
        && source == SessionSourceFilter::All
        && !active_only
        && !diagnostics.degraded()
    {
        if let Ok(index) = ConfigManager::config_dir()
            .and_then(|dir| crate::session_search::SearchTextIndex::open(&dir))
        {
            // Ignored sessions still exist, so their index entries are not orphans.
            let live: Vec<&Path> = all_sessions
                .iter()
                .chain(&ignored_sessions)
                .filter(|s| s.source != "agy")
                .map(|s| s.file_path.as_path())
                .collect();
            if let Err(e) = index.retain_sources(&live) {
                log::debug!("search index cleanup skipped: {e:#}");
            }
        }
    }

    // Cleaned sessions stay findable without crowding the list: folded into a count.
    let is_recycled =
        |r: &SessionSearchResult| visibility_label(&r.summary, &visibility) == "recycled";
    let mut folded_recycled = 0;
    if !include_recycled {
        session_results.retain(|result| {
            let folded = is_recycled(result);
            folded_recycled += usize::from(folded && result.match_mode == MatchMode::And);
            !folded
        });
    }
    // JSON keeps one wording whatever the interface language is.
    let english = !json_output && !crate::i18n::is_zh();
    let recycled_note = (folded_recycled > 0).then(|| {
        if english {
            format!("{folded_recycled} more matching sessions in the recycle store; add --include-hidden to show them")
        } else {
            format!("回收区另有 {folded_recycled} 个会话命中；加 --include-hidden 展开")
        }
    });

    // 6. Count totals
    let memory_match_count: usize = memory_results.iter().map(|r| r.matches.len()).sum();
    let session_match_count: usize = session_results.iter().map(|r| r.matches.len()).sum();
    let total_matches = memory_match_count + session_match_count;
    let total_sessions = session_results.len();

    // No session holds every keyword: also show the caller's project's latest sessions.
    let full_match = has_full_match(&session_results);
    let fallback = if !full_match {
        build_search_fallback(
            &all_sessions,
            current_project.as_deref(),
            current_session_id.as_deref(),
        )
    } else {
        Vec::new()
    };
    let mut hint = (!full_match)
        .then(|| search_zero_hint(keywords, phrase, english))
        .flatten()
        .map(str::to_string);
    if session_results.is_empty() && !ignored_sessions.is_empty() {
        let count = ignored_sessions.len();
        let ignored_hint = if english {
            format!("{count} sessions belong to ignored projects and were not searched; add --include-ignored to search them too")
        } else {
            format!(
                "有 {count} 个会话所在的项目被忽略，没有参与搜索；加 --include-ignored 可一起搜"
            )
        };
        let separator = if english { "; " } else { "；" };
        hint = Some(match hint {
            Some(hint) => format!("{hint}{separator}{ignored_hint}"),
            None => ignored_hint,
        });
    }
    diagnostics.search_load_ms = elapsed_millis(search_started);

    let shown_sessions = &session_results[..total_sessions.min(limit)];
    let shown_memory = &memory_results[..memory_results.len().min(limit)];

    // 7. Output
    if json_output {
        let session_json: Vec<serde_json::Value> = shown_sessions
            .iter()
            .map(|r| {
                serde_json::json!({
                    "session_id": r.summary.session_id,
                    "source": r.summary.source,
                    "project": r.summary.project_name,
                    "title": r.summary.display_title(JSON_TITLE_CHARS),
                    "visibility": visibility_label(&r.summary, &visibility),
                    "last_activity": r.summary.last_activity,
                    "message_count": r.summary.message_count,
                    "match_mode": if r.match_mode == MatchMode::And { "and" } else { "or" },
                    "match_in": match r.match_source {
                        MatchSource::Content => "messages",
                        MatchSource::ToolOutput => "tool_output",
                    },
                    "current_session": r.current,
                    "proximity": proximity_score(r.best_gap),
                    "keyword_gap": r.best_gap,
                    "keywords_matched": r.keywords_matched,
                    "match_count": r.matches.len(),
                    "matches": &r.matches[..r.matches.len().min(SHOWN_MATCHES_PER_SESSION)],
                })
            })
            .collect();
        let memory_json: Vec<serde_json::Value> = shown_memory
            .iter()
            .map(|r| {
                serde_json::json!({
                    "project": r.project,
                    "file": r.file,
                    "match_count": r.matches.len(),
                    "matches": &r.matches[..r.matches.len().min(SHOWN_MATCHES_PER_SESSION)],
                })
            })
            .collect();

        let mut payload = serde_json::json!({
            "query": query_display,
            "keywords": keywords,
            "total_matches": total_matches,
            "total_sessions": total_sessions,
            "ignored_sessions": ignored_sessions.len(),
            "recycled_sessions": folded_recycled,
            "current_project": current_project,
            "tool_output_searched": match tool_output_scope {
                ToolOutputScope::None => "none",
                ToolOutputScope::Project(_) => "project",
                ToolOutputScope::All => "all",
            },
            "memory_results": memory_json,
            "session_results": session_json,
        });
        if !fallback.is_empty() {
            payload["fallback"] = serde_json::json!({
                "reason": if session_results.is_empty() { "no_session_match" } else { "no_full_match" },
                "project": current_project,
                "recent_sessions": fallback,
            });
        }
        if let Some(ref hint) = hint {
            payload["hint"] = serde_json::json!(hint);
        }
        if let Some(ref note) = recycled_note {
            payload["recycled_hint"] = serde_json::json!(note);
        }
        let payload = attach_scan_diagnostics(payload, &diagnostics);
        println!("{}", serde_json::to_string(&payload)?);
        return Ok(());
    }

    // Text output
    let is_tty = atty::is(atty::Stream::Stdout);
    let paint = |text: String, style: fn(String) -> colored::ColoredString| {
        if is_tty {
            style(text).to_string()
        } else {
            text
        }
    };

    if total_matches == 0 {
        println!(
            "{}",
            tr!(
                "[0 处命中 | 关键词: \"{}\"]",
                "[0 results | query: \"{}\"]",
                query_display
            )
        );
        if let Some(hint) = hint {
            println!(
                "{}",
                paint(tr!("提示: {}", "hint: {}", hint), |t| t.yellow())
            );
        }
        if let Some(note) = recycled_note {
            println!("[{note}]");
        }
        print_search_fallback(&fallback, current_project.as_deref(), is_tty);
        return Ok(());
    }

    // Header
    if memory_match_count > 0 && session_match_count > 0 {
        println!(
            "{}",
            tr!(
                "[共 {} 处命中：记忆文件 {} 处，会话 {} 处（{} 个会话） | 关键词: \"{}\"]",
                "[{} matches: {} in memory, {} in {} sessions | query: \"{}\"]",
                total_matches,
                memory_match_count,
                session_match_count,
                total_sessions,
                query_display
            )
        );
    } else if memory_match_count > 0 {
        println!(
            "{}",
            tr!(
                "[记忆文件 {} 处命中 | 关键词: \"{}\"]",
                "[{} matches in memory | query: \"{}\"]",
                memory_match_count,
                query_display
            )
        );
    } else {
        println!(
            "{}",
            tr!(
                "[{} 处命中，{} 个会话 | 关键词: \"{}\"]",
                "[{} matches in {} sessions | query: \"{}\"]",
                session_match_count,
                total_sessions,
                query_display
            )
        );
    }
    println!();

    let multi_keyword = keywords.len() > 1;
    let mode_label = |mode: &MatchMode| match mode {
        MatchMode::And => tr!("[AND] 全部命中: {}", "[AND] all of: {}", query_display),
        MatchMode::Or => tr!("[OR] 部分命中: {}", "[OR] any of: {}", query_display),
    };

    // Memory results first
    if !shown_memory.is_empty() {
        println!(
            "{}",
            paint(tr!("=== 记忆文件 ===", "=== Memory ==="), |t| t
                .cyan()
                .bold())
        );
        let mut prev_mode: Option<&MatchMode> = None;
        for result in shown_memory {
            if multi_keyword && prev_mode != Some(&result.match_mode) {
                println!("{}", paint(mode_label(&result.match_mode), |t| t.yellow()));
                prev_mode = Some(&result.match_mode);
            }
            let header = format!("--- {} | {} ---", result.project, result.file);
            println!("{}", paint(header, |t| t.dimmed()));
            for m in result.matches.iter().take(SHOWN_MATCHES_PER_SESSION) {
                println!("  {}", m.snippet);
            }
            println!();
        }
    }

    // Session results
    if !shown_sessions.is_empty() {
        if !shown_memory.is_empty() {
            println!(
                "{}",
                paint(tr!("=== 会话 ===", "=== Sessions ==="), |t| t
                    .cyan()
                    .bold())
            );
        }
        let mut prev_mode: Option<&MatchMode> = None;
        for result in shown_sessions {
            if multi_keyword && prev_mode != Some(&result.match_mode) {
                println!("{}", paint(mode_label(&result.match_mode), |t| t.yellow()));
                prev_mode = Some(&result.match_mode);
            }
            let time_str = result
                .summary
                .last_activity
                .as_ref()
                .map(|t| format_compact_relative_time(t))
                .unwrap_or_else(|| "?".to_string());

            let marker = visibility_prefix(&result.summary, &visibility);
            let mut marker_prefix = if marker.is_empty() {
                String::new()
            } else {
                format!("{} ", marker)
            };
            // Flag sessions where the keywords sit right next to each other.
            if multi_keyword && result.best_gap == Some(0) {
                marker_prefix.push_str("⚡ ");
            }
            if result.current {
                marker_prefix.push_str(&tr!("(当前会话) ", "(current) "));
            }
            let header = tr!(
                "--- {}[{}] {} | {} | {} | {} | {} 条 ---",
                "--- {}[{}] {} | {} | {} | {} | {} msgs ---",
                marker_prefix,
                source_label(&result.summary.source),
                result.summary.session_id,
                result.summary.project_name,
                result.summary.display_title(40),
                time_str,
                result.summary.message_count
            );
            println!("{}", paint(header, |t| t.dimmed()));

            for m in result.matches.iter().take(SHOWN_MATCHES_PER_SESSION) {
                let role_tag = match m.role.as_str() {
                    "user" => "U",
                    "tool" => "T",
                    _ => "A",
                };
                println!("  [{}] {}", role_tag, m.snippet);
            }
            let hidden = result
                .matches
                .len()
                .saturating_sub(SHOWN_MATCHES_PER_SESSION);
            if hidden > 0 {
                println!(
                    "{}",
                    tr!(
                        "  … 本会话另有 {} 处",
                        "  … +{} more in this session",
                        hidden
                    )
                );
            }
            println!();
        }
    }

    if !full_match {
        if let Some(hint) = hint {
            println!(
                "{}",
                paint(tr!("提示: {}", "hint: {}", hint), |t| t.yellow())
            );
        }
        print_search_fallback(&fallback, current_project.as_deref(), is_tty);
    }

    // Footer
    if total_sessions > shown_sessions.len() {
        println!(
            "{}",
            tr!(
                "[显示 {} / {} 个会话 | 加 -n {} 查看全部]",
                "[showing {} of {} sessions | use -n {} to see more]",
                shown_sessions.len(),
                total_sessions,
                total_sessions
            )
        );
    }
    if let Some(note) = recycled_note {
        println!("[{note}]");
    }

    Ok(())
}

pub(super) fn print_search_fallback(
    fallback: &[SearchFallbackSession],
    project: Option<&str>,
    is_tty: bool,
) {
    if fallback.is_empty() {
        return;
    }
    let heading = match project {
        Some(p) => tr!(
            "没有会话同时包含所有关键词。{} 的近期会话:",
            "No session matched every keyword. Recent sessions in {}:",
            p
        ),
        None => tr!(
            "没有会话同时包含所有关键词。近期会话:",
            "No session matched every keyword. Most recent sessions:"
        ),
    };
    println!();
    if is_tty {
        println!("{}", heading.cyan());
    } else {
        println!("{}", heading);
    }
    for s in fallback {
        let time_str = s
            .last_activity
            .as_ref()
            .map(|t| format_compact_relative_time(t))
            .unwrap_or_else(|| "?".to_string());
        println!(
            "{}",
            tr!(
                "--- [{}] {} | {} | {} | {} | {} 条 ---",
                "--- [{}] {} | {} | {} | {} | {} msgs ---",
                source_label(&s.source),
                s.session_id,
                s.project,
                s.title,
                time_str,
                s.message_count
            )
        );
        for msg in &s.recent_messages {
            println!("  • {}", msg);
        }
    }
}
