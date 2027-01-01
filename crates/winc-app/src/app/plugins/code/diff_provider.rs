//! 代码插件为原生差异视图提供结构化高亮：`winc/diff` 请求的发出、超时回退与应答解读。

use std::collections::HashMap;
use std::ops::Range;
use std::time::{Duration, Instant};

use ropey::Rope;
use winc_editor::DocumentId;
use winc_editor::diff_view::{DiffMark, DiffMarkKind, ExternalMarks};
use winc_editor::shell::PLUGIN_TEXT_LIMIT;
use winc_i18n::t;

use super::messages::{MAX_TEXT, plain, position};
use super::*;

/// 请求的方法名。
const METHOD: &str = "winc/diff";
/// 单侧最多接受的结构化标记数量。
const MAX_MARKS_PER_SIDE: usize = 20_000;
/// 等待插件进程就绪时的重试间隔。
const WAIT_POLL: Duration = Duration::from_millis(50);
/// 请求超时时限（含进程启动时间）。
pub(in crate::app::plugins::code) const TIMEOUT: Duration = Duration::from_secs(3);

/// 标识一份差异快照，避免同一版本重复向插件发起请求。
#[derive(Debug, Clone, PartialEq, Eq)]
struct DiffKey {
    tab_revision: u64,
    old_rev: u64,
    new_rev: u64,
    old_bytes: usize,
    new_bytes: usize,
    plugin: String,
}

/// 正在等待插件应答的 `winc/diff` 请求。
struct PendingDiff {
    plugin: String,
    call: Option<(u64, u64)>,
    key: DiffKey,
    started: Instant,
    timeout: Duration,
}

/// 原生差异视图的外部差异提供者调度状态。
#[derive(Default)]
pub(in crate::app) struct DiffProviderState {
    last: HashMap<DocumentId, DiffKey>,
    pending: HashMap<DocumentId, PendingDiff>,
}

/// 返回一行去掉换行符后的字符数。
fn content_len(line: ropey::RopeSlice<'_>) -> usize {
    let mut len = line.len_chars();
    if len > 0 && line.char(len - 1) == '\n' {
        len -= 1;
    }
    if len > 0 && line.char(len - 1) == '\r' {
        len -= 1;
    }
    len
}

/// 把一侧的标记数组解读为按 0 起行号索引的 [`DiffMark`] 列表。
fn parse_side_marks(
    items: &[Json],
    text: &Rope,
    bad: &dyn Fn() -> String,
) -> Result<Vec<Vec<DiffMark>>, String> {
    if items.len() > MAX_MARKS_PER_SIDE {
        return Err(bad());
    }
    let line_count = text.len_lines();
    let mut per_line = vec![Vec::new(); line_count];
    for item in items {
        let Some(start) = position(item.get("start")) else {
            return Err(bad());
        };
        let Some(end) = position(item.get("end")) else {
            return Err(bad());
        };
        let (s_line, s_col) = (start.line, start.column);
        let (e_line, e_col) = (end.line, end.column);
        let kind = match item.get("kind").and_then(Json::as_str) {
            Some("insert") => DiffMarkKind::Insert,
            Some("delete") => DiffMarkKind::Delete,
            Some("update") => DiffMarkKind::Update,
            Some("move") => DiffMarkKind::Move,
            _ => return Err(bad()),
        };
        let target_line = match item.get("targetLine") {
            None | Some(Json::Null) => None,
            Some(Json::Number(n))
                if n.is_finite() && *n >= 1.0 && *n <= f64::from(u32::MAX) && n.fract() == 0.0 =>
            {
                Some(*n as usize - 1)
            }
            Some(_) => return Err(bad()),
        };
        let start_row = s_line - 1;
        let start_col = s_col - 1;
        let mut end_row = e_line - 1;
        let end_col = e_col - 1;
        if start_row >= line_count {
            continue;
        }
        if (end_row, end_col) < (start_row, start_col) {
            continue;
        }
        // 半开边界 `(end_row, col: 0)` 不在下一行产生零宽标记。
        let mut inclusive_end_col = end_col;
        if end_row > start_row && end_col == 0 {
            end_row -= 1;
            inclusive_end_col = content_len(text.line(end_row.min(line_count - 1)));
        }
        let last_row = end_row.min(line_count - 1);
        for (row, bucket) in per_line
            .iter_mut()
            .enumerate()
            .take(last_row + 1)
            .skip(start_row)
        {
            let width = content_len(text.line(row));
            let from = if row == start_row {
                start_col.min(width)
            } else {
                0
            };
            let to = if row == end_row {
                inclusive_end_col.min(width)
            } else {
                width
            };
            if from < to {
                bucket.push(DiffMark {
                    range: Range {
                        start: from,
                        end: to,
                    },
                    kind,
                    target_line,
                });
            }
        }
    }
    for marks in &mut per_line {
        marks.sort_by_key(|m| m.range.start);
    }
    Ok(per_line)
}

/// 解读 `winc/diff` 的应答正文；返回 `Ok(None)` 表示回退到内置差异标记。
pub(super) fn parse_diff_reply(
    body: &str,
    old: &Rope,
    new: &Rope,
) -> Result<Option<ExternalMarks>, String> {
    let bad = || format!("invalid {METHOD} reply");
    let message = Json::parse(body).ok_or_else(bad)?;
    if let Some(error) = message.get("error") {
        let reason = error.get("message").and_then(Json::as_str).unwrap_or("");
        return Err(plain(reason, MAX_TEXT, false));
    }
    let result = match message.get("result") {
        None | Some(Json::Null) => return Ok(None),
        Some(obj @ Json::Object(_)) => obj,
        Some(_) => return Err(bad()),
    };
    let old_items = match result.get("old") {
        None | Some(Json::Null) => &[][..],
        Some(Json::Array(items)) => items.as_slice(),
        Some(_) => return Err(bad()),
    };
    let new_items = match result.get("new") {
        None | Some(Json::Null) => &[][..],
        Some(Json::Array(items)) => items.as_slice(),
        Some(_) => return Err(bad()),
    };
    Ok(Some(ExternalMarks {
        old: parse_side_marks(old_items, old, &bad)?,
        new: parse_side_marks(new_items, new, &bad)?,
    }))
}

impl App {
    /// 返回为语言 `language` 声明了 `main.diff` 的第一个已启用代码插件标识。
    pub(in crate::app) fn code_diff_provider(&self, language: &str) -> Option<&str> {
        let active = self.contributions()?;
        (active.code_diff_providers.iter())
            .find(|id| (active.code.get(*id)).is_some_and(|code| code.diffs(language)))
            .map(String::as_str)
    }

    /// 检查插件 `plugin` 的文件权限是否允许读取差异视图的文件路径。
    fn code_diff_reaches(&self, plugin: &str, path: Option<&std::path::Path>) -> bool {
        let grants = self
            .contributions()
            .and_then(|active| active.code.get(plugin))
            .map_or(&[][..], |code| &code.grants);
        match path {
            None => scope::untitled_permitted(grants),
            Some(path) => {
                let roots = super::super::file_pages::editor_roots(&self.editor);
                match scope::root(grants, roots.primary()) {
                    Ok(None) => true,
                    Ok(Some(_)) => scope::inside_roots(path, roots),
                    Err(_) => false,
                }
            }
        }
    }

    /// 检查差异标签 `index` 是否需要向外部差异提供者请求结构化标记。
    pub(in crate::app) fn sync_diff_provider(&mut self, index: usize) {
        let Some((
            doc_id,
            tab_revision,
            language,
            file_path,
            old_rev,
            new_rev,
            old_bytes,
            new_bytes,
        )) = self.editor.documents.get(index).and_then(|doc| {
            let view = doc.diff.as_deref()?;
            if view.image.is_some() || view.hunks.is_empty() {
                return None;
            }
            Some((
                doc.id,
                doc.revision,
                view.new.highlighter.language().id,
                view.file_path().map(std::path::Path::to_path_buf),
                view.old.revision(),
                view.new.revision(),
                view.old.text.len_bytes(),
                view.new.text.len_bytes(),
            ))
        })
        else {
            return;
        };
        if self.combined_tab().is_some_and(|t| t.doc == doc_id) {
            return;
        }
        let Some(plugin) = self.code_diff_provider(language).map(str::to_owned) else {
            return;
        };
        if !self.code_diff_reaches(&plugin, file_path.as_deref()) {
            return;
        }
        let key = DiffKey {
            tab_revision,
            old_rev,
            new_rev,
            old_bytes,
            new_bytes,
            plugin: plugin.clone(),
        };
        if self.diff.provider.last.get(&doc_id) == Some(&key) {
            return;
        }
        if let Some(prev) = self.diff.provider.pending.remove(&doc_id)
            && let Some(call) = prev.call
        {
            self.code_document_cancel(&prev.plugin, call);
        }
        self.diff.provider.last.insert(doc_id, key.clone());
        if old_bytes.saturating_add(new_bytes) > PLUGIN_TEXT_LIMIT {
            return;
        }
        if self.code_activate(&plugin, false).is_err() {
            return;
        }
        self.diff.provider.pending.insert(
            doc_id,
            PendingDiff {
                plugin,
                call: None,
                key,
                started: Instant::now(),
                timeout: TIMEOUT,
            },
        );
        self.send_diff_provider_call(doc_id);
    }

    /// 进程就绪时发出等待中的 `winc/diff` 请求。
    fn send_diff_provider_call(&mut self, doc_id: DocumentId) {
        let Some((plugin, key)) = self
            .diff
            .provider
            .pending
            .get(&doc_id)
            .filter(|p| p.call.is_none())
            .map(|p| (p.plugin.clone(), p.key.clone()))
        else {
            return;
        };
        let Some(generation) = self
            .plugins
            .as_ref()
            .and_then(|p| p.code.running.get(&plugin))
            .filter(|p| p.running())
            .map(|p| p.generation)
        else {
            return;
        };
        let Some((language, path, old_text, old_title, new_text, new_title)) = self
            .editor
            .document(doc_id)
            .filter(|doc| doc.revision == key.tab_revision)
            .and_then(|doc| {
                let view = doc.diff.as_deref()?;
                if view.old.revision() != key.old_rev || view.new.revision() != key.new_rev {
                    return None;
                }
                Some((
                    view.new.highlighter.language().id.to_owned(),
                    view.file_path().map(|p| p.to_string_lossy().into_owned()),
                    view.old.text.to_string(),
                    view.old.title.clone(),
                    view.new.text.to_string(),
                    view.new.title.clone(),
                ))
            })
        else {
            self.diff.provider.pending.remove(&doc_id);
            return;
        };
        let mut fields = vec![
            ("language", Json::String(language)),
            (
                "old",
                Json::object([
                    ("text", Json::String(old_text)),
                    ("title", Json::String(old_title)),
                ]),
            ),
            (
                "new",
                Json::object([
                    ("text", Json::String(new_text)),
                    ("title", Json::String(new_title)),
                ]),
            ),
        ];
        if let Some(path) = path {
            fields.push(("path", Json::String(path)));
        }
        let Some(process) = self
            .plugins
            .as_mut()
            .and_then(|p| p.code.running.get_mut(&plugin))
        else {
            return;
        };
        process.tokens += 1;
        let token = process.tokens;
        let body = messages::request(Json::Number(token as f64), METHOD, Json::object(fields));
        if process.send(body, Instant::now())
            && let Some(pending) = self.diff.provider.pending.get_mut(&doc_id)
        {
            pending.call = Some((generation, token));
        }
    }

    /// 处理插件 `plugin` 对 `winc/diff` 请求 `id` 的应答；匹配并处理时返回 `true`。
    pub(super) fn code_diff_reply(&mut self, plugin: &str, id: u64, body: Option<&str>) -> bool {
        let Some(generation) = self
            .plugins
            .as_ref()
            .and_then(|p| p.code.running.get(plugin))
            .map(|p| p.generation)
        else {
            return false;
        };
        let call = (generation, id);
        let Some(doc_id) = self
            .diff
            .provider
            .pending
            .iter()
            .find_map(|(&doc_id, pending)| {
                (pending.plugin == plugin && pending.call == Some(call)).then_some(doc_id)
            })
        else {
            return false;
        };
        let Some(pending) = self.diff.provider.pending.remove(&doc_id) else {
            return false;
        };
        let Some((old, new)) = self
            .editor
            .document(doc_id)
            .filter(|doc| doc.revision == pending.key.tab_revision)
            .and_then(|doc| {
                let view = doc.diff.as_deref()?;
                (view.old.revision() == pending.key.old_rev
                    && view.new.revision() == pending.key.new_rev)
                    .then(|| (view.old.text.clone(), view.new.text.clone()))
            })
        else {
            return true;
        };
        let outcome = match body {
            Some(body) => parse_diff_reply(body, &old, &new),
            None => Err(format!("{METHOD} reply too large")),
        };
        match outcome {
            Ok(Some(marks)) => {
                if let Some(view) = self
                    .editor
                    .document_mut(doc_id)
                    .and_then(|doc| doc.diff.as_deref_mut())
                {
                    view.external_marks = Some(marks);
                    self.request_redraw();
                }
            }
            Ok(None) => {}
            Err(reason) => {
                let line = t!(
                    "plugin-log-code-request-failed",
                    method = METHOD,
                    reason = reason.as_str()
                );
                self.code_log(plugin, &line);
            }
        }
        true
    }

    /// 推进等待中的 `winc/diff` 请求并清理超时或已失效条目。
    pub(in crate::app) fn diff_provider_tick(&mut self, now: Instant) -> Option<Instant> {
        let closed_last: Vec<DocumentId> = self
            .diff
            .provider
            .last
            .keys()
            .copied()
            .filter(|&doc_id| self.editor.document(doc_id).is_none())
            .collect();
        for doc_id in closed_last {
            self.diff.provider.last.remove(&doc_id);
        }
        let waiting: Vec<DocumentId> = self
            .diff
            .provider
            .pending
            .iter()
            .filter(|(_, p)| p.call.is_none() && now < p.started + p.timeout)
            .map(|(&id, _)| id)
            .collect();
        for doc_id in waiting {
            self.send_diff_provider_call(doc_id);
        }
        let mut next: Option<Instant> = None;
        let mut expired = Vec::new();
        let mut drop_ids = Vec::new();
        for (&doc_id, pending) in &self.diff.provider.pending {
            let alive = self
                .plugins
                .as_ref()
                .and_then(|p| p.code.running.get(&pending.plugin))
                .is_some_and(|p| p.live());
            if !alive || self.editor.document(doc_id).is_none() {
                drop_ids.push(doc_id);
                continue;
            }
            let at = pending.started + pending.timeout;
            if now >= at {
                expired.push(doc_id);
            } else {
                let wake = if pending.call.is_none() {
                    (now + WAIT_POLL).min(at)
                } else {
                    at
                };
                next = Some(next.map_or(wake, |n| n.min(wake)));
            }
        }
        for doc_id in drop_ids {
            self.diff.provider.pending.remove(&doc_id);
        }
        for doc_id in expired {
            if let Some(pending) = self.diff.provider.pending.remove(&doc_id) {
                if let Some(call) = pending.call {
                    self.code_document_cancel(&pending.plugin, call);
                }
                let line = t!(
                    "plugin-log-code-request-failed",
                    method = METHOD,
                    reason = "timeout"
                );
                self.code_log(&pending.plugin, &line);
            }
        }
        next
    }

    /// 插件 `plugin` 停止时清理其尚未完成的 `winc/diff` 请求与缓存键。
    pub(in crate::app) fn fail_plugin_diffs(&mut self, plugin: &str) {
        self.diff
            .provider
            .pending
            .retain(|_, pending| pending.plugin != plugin);
        self.diff
            .provider
            .last
            .retain(|_, key| key.plugin != plugin);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_diff_reply_handles_kinds_and_move_target() {
        let old = Rope::from_str("let a = 1;\nfn moved() {}\n");
        let new = Rope::from_str("let b = 2;\nfn moved() {}\n");
        let body = r#"{
            "jsonrpc": "2.0",
            "id": 1,
            "result": {
                "old": [
                    { "start": { "line": 1, "column": 5 }, "end": { "line": 1, "column": 6 }, "kind": "delete" },
                    { "start": { "line": 2, "column": 1 }, "end": { "line": 2, "column": 14 }, "kind": "move", "targetLine": 2 }
                ],
                "new": [
                    { "start": { "line": 1, "column": 5 }, "end": { "line": 1, "column": 6 }, "kind": "insert" },
                    { "start": { "line": 1, "column": 9 }, "end": { "line": 1, "column": 10 }, "kind": "update" }
                ]
            }
        }"#;
        let marks = parse_diff_reply(body, &old, &new).unwrap().unwrap();
        assert_eq!(marks.old[0].len(), 1);
        assert_eq!(marks.old[0][0].kind, DiffMarkKind::Delete);
        assert_eq!(marks.old[0][0].range, 4..5);
        assert_eq!(marks.old[1][0].kind, DiffMarkKind::Move);
        assert_eq!(marks.old[1][0].target_line, Some(1));
        assert_eq!(marks.new[0].len(), 2);
        assert_eq!(marks.new[0][0].kind, DiffMarkKind::Insert);
        assert_eq!(marks.new[0][1].kind, DiffMarkKind::Update);
    }

    #[test]
    fn parse_diff_reply_splits_multiline_and_handles_half_open_boundary() {
        let old = Rope::from_str("alpha\nbeta\ngamma\n");
        let new = Rope::from_str("alpha\nbeta\ngamma\n");
        let body = r#"{
            "jsonrpc": "2.0",
            "id": 2,
            "result": {
                "old": [
                    { "start": { "line": 1, "column": 1 }, "end": { "line": 3, "column": 1 }, "kind": "update" }
                ],
                "new": []
            }
        }"#;
        let marks = parse_diff_reply(body, &old, &new).unwrap().unwrap();
        assert_eq!(marks.old[0].len(), 1);
        assert_eq!(marks.old[0][0].range, 0..5);
        assert_eq!(marks.old[1].len(), 1);
        assert_eq!(marks.old[1][0].range, 0..4);
        assert!(marks.old[2].is_empty());
    }

    #[test]
    fn parse_diff_reply_handles_null_and_error() {
        let text = Rope::from_str("a\n");
        assert!(
            parse_diff_reply(r#"{"jsonrpc":"2.0","id":1,"result":null}"#, &text, &text)
                .unwrap()
                .is_none()
        );
        let err = parse_diff_reply(
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"boom"}}"#,
            &text,
            &text,
        )
        .unwrap_err();
        assert_eq!(err, "boom");
    }

    #[test]
    fn parse_diff_reply_rejects_invalid_target_line() {
        let text = Rope::from_str("let a = 1;\n");
        for bad_target in ["0", "-1", "1.5", "1e30"] {
            let body = format!(
                r#"{{"jsonrpc":"2.0","id":1,"result":{{"old":[{{"start":{{"line":1,"column":1}},"end":{{"line":1,"column":4}},"kind":"move","targetLine":{bad_target}}}],"new":[]}}}}"#
            );
            assert!(
                parse_diff_reply(&body, &text, &text).is_err(),
                "expected invalid targetLine={bad_target} to be rejected"
            );
        }
    }
}
