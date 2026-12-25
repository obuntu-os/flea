//! Native Windows session Undo/Redo journal and atomic two-phase Bulk Rename.
//! Supports undo & redo of `mkdir`, `newfile`, `rename`, `bulkrename`, `duplicate`,
//! `copy`, `move`, `link`, `pasteimage`, and `trash` (restoring from Windows Recycle Bin).

use crate::win_backend::{fast_fs, flea_to_win, recycle_bin, win_to_flea};
use flea::json::escape;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;

const MAX_JOURNAL: usize = 64;
const TEMP_PREFIX: &str = ".flea-bulk-";

#[derive(Clone, Debug)]
pub enum UndoStep {
    /// Created a new file or folder (or copy/duplicate/link/pasted image) at `path`.
    Created { path: PathBuf },
    /// Moved or renamed `from` -> `to`.
    Moved { from: PathBuf, to: PathBuf },
    /// Sent `original_win` to the Windows Recycle Bin.
    Trashed { original_win: PathBuf },
}

#[derive(Clone, Debug)]
pub struct UndoEntry {
    pub op: String,
    pub steps: Vec<UndoStep>,
}

#[derive(Default)]
pub struct UndoJournal {
    undo_stack: Vec<UndoEntry>,
    redo_stack: Vec<UndoEntry>,
}

impl UndoJournal {
    pub fn record(&mut self, op: impl Into<String>, steps: Vec<UndoStep>) {
        if steps.is_empty() {
            return;
        }
        self.redo_stack.clear();
        self.undo_stack.push(UndoEntry {
            op: op.into(),
            steps,
        });
        if self.undo_stack.len() > MAX_JOURNAL {
            self.undo_stack.remove(0);
        }
    }

    pub fn undo(&mut self, bin: &mut recycle_bin::RecycleBinState) -> String {
        let Some(entry) = self.undo_stack.pop() else {
            return r#"{"t":"undone","op":"","ok":false}"#.to_string();
        };
        let mut redo_steps = Vec::with_capacity(entry.steps.len());
        let mut all_ok = true;

        for step in entry.steps.iter().rev() {
            match step {
                UndoStep::Created { path } => {
                    if path.exists() || path.symlink_metadata().is_ok() {
                        if fast_fs::send_many_to_recycle_bin(std::slice::from_ref(path)) {
                            redo_steps.push(UndoStep::Trashed {
                                original_win: path.clone(),
                            });
                        } else {
                            fast_fs::delete_paths_fast(std::slice::from_ref(path));
                        }
                    }
                }
                UndoStep::Moved { from, to } => {
                    if to.symlink_metadata().is_ok() && from.symlink_metadata().is_err() {
                        if fs::rename(to, from).is_ok() {
                            redo_steps.push(UndoStep::Moved {
                                from: to.clone(),
                                to: from.clone(),
                            });
                        } else if fast_fs::copy_tree_fast(to, from).is_ok() {
                            fast_fs::delete_paths_fast(std::slice::from_ref(to));
                            redo_steps.push(UndoStep::Moved {
                                from: to.clone(),
                                to: from.clone(),
                            });
                        } else {
                            all_ok = false;
                        }
                    } else {
                        all_ok = false;
                    }
                }
                UndoStep::Trashed { original_win } => {
                    if bin.restore_by_original_path(original_win) {
                        redo_steps.push(UndoStep::Created {
                            path: original_win.clone(),
                        });
                    } else {
                        all_ok = false;
                    }
                }
            }
        }

        if !redo_steps.is_empty() {
            self.redo_stack.push(UndoEntry {
                op: entry.op.clone(),
                steps: redo_steps,
            });
        }
        format!(
            r#"{{"t":"undone","op":"{}","ok":{all_ok}}}"#,
            escape(&entry.op)
        )
    }

    pub fn redo(&mut self, bin: &mut recycle_bin::RecycleBinState) -> String {
        let Some(entry) = self.redo_stack.pop() else {
            return r#"{"t":"redone","op":"","ok":false}"#.to_string();
        };
        let mut undo_steps = Vec::with_capacity(entry.steps.len());
        let mut all_ok = true;

        for step in entry.steps.iter().rev() {
            match step {
                UndoStep::Created { path } => {
                    if path.exists() || path.symlink_metadata().is_ok() {
                        if fast_fs::send_many_to_recycle_bin(std::slice::from_ref(path)) {
                            undo_steps.push(UndoStep::Trashed {
                                original_win: path.clone(),
                            });
                        } else {
                            all_ok = false;
                        }
                    }
                }
                UndoStep::Moved { from, to } => {
                    if to.symlink_metadata().is_ok() && from.symlink_metadata().is_err() {
                        if fs::rename(to, from).is_ok() {
                            undo_steps.push(UndoStep::Moved {
                                from: to.clone(),
                                to: from.clone(),
                            });
                        } else if fast_fs::copy_tree_fast(to, from).is_ok() {
                            fast_fs::delete_paths_fast(std::slice::from_ref(to));
                            undo_steps.push(UndoStep::Moved {
                                from: to.clone(),
                                to: from.clone(),
                            });
                        } else {
                            all_ok = false;
                        }
                    } else {
                        all_ok = false;
                    }
                }
                UndoStep::Trashed { original_win } => {
                    if bin.restore_by_original_path(original_win) {
                        undo_steps.push(UndoStep::Created {
                            path: original_win.clone(),
                        });
                    } else {
                        all_ok = false;
                    }
                }
            }
        }

        if !undo_steps.is_empty() {
            self.undo_stack.push(UndoEntry {
                op: entry.op.clone(),
                steps: undo_steps,
            });
        }
        format!(
            r#"{{"t":"redone","op":"{}","ok":{all_ok}}}"#,
            escape(&entry.op)
        )
    }
}

fn valid_windows_leaf(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name.len() > 255 {
        return false;
    }
    !name
        .chars()
        .any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0' | '\r' | '\n'))
}

/// Validates and executes an atomic two-phase bulk rename (handles swaps and cycles via temp names).
/// Returns `(reply_line, Option<UndoEntry>)`.
pub fn bulk_rename(paths: &[String], names: &[String]) -> (String, Option<UndoEntry>) {
    let fail = |msg: &str| {
        (
            format!(
                r#"{{"t":"error","where":"bulkrename","path":"","msg":"{}","mode":0}}"#,
                escape(msg)
            ),
            None,
        )
    };

    if paths.is_empty() || paths.len() != names.len() {
        return fail("Bulk rename needs the same number of names as items.");
    }

    let mut sources = Vec::with_capacity(paths.len());
    for p in paths {
        let Some(wp) = flea_to_win(p) else {
            return fail("Bulk rename needs valid absolute paths.");
        };
        sources.push(wp);
    }

    let parent = match sources[0].parent() {
        Some(p) => p.to_path_buf(),
        None => return fail("Bulk rename works in one folder at a time."),
    };
    let mut seen_src = BTreeSet::new();
    for s in &sources {
        if s.parent() != Some(parent.as_path()) {
            return fail("Bulk rename works in one folder at a time.");
        }
        let key = s.to_string_lossy().to_ascii_lowercase();
        if !seen_src.insert(key) {
            return fail("Bulk rename needs unique paths.");
        }
        if s.symlink_metadata().is_err() {
            return fail("Bulk rename refused: a selected item disappeared.");
        }
    }

    let mut seen_names = BTreeSet::new();
    let mut plan: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut unchanged = 0usize;
    for (src, name) in sources.iter().zip(names.iter()) {
        if !valid_windows_leaf(name) {
            return fail("Bulk rename refused: a name contains invalid Windows characters.");
        }
        // NTFS is case-insensitive by default, so detect case-insensitive destination collisions too.
        if !seen_names.insert(name.to_ascii_lowercase()) {
            return fail("Bulk rename refused: two destination names collide.");
        }
        let dst = parent.join(name);
        if dst == *src {
            unchanged += 1;
            continue;
        }
        plan.push((src.clone(), dst));
    }

    // Refuse overwriting an existing file that is NOT one of the batch's own sources.
    for (_, dst) in &plan {
        let dst_key = dst.to_string_lossy().to_ascii_lowercase();
        if dst.symlink_metadata().is_ok() && !seen_src.contains(&dst_key) {
            return fail("Bulk rename refused: a destination already exists.");
        }
    }

    if plan.is_empty() {
        return (
            format!(r#"{{"t":"bulkrenamed","ok":0,"unchanged":{unchanged}}}"#),
            None,
        );
    }

    // Identify sources that collide (case-insensitively) with any destination in the batch (swaps/cycles/case-only renames).
    let dest_keys: BTreeSet<String> = plan
        .iter()
        .map(|(_, d)| d.to_string_lossy().to_ascii_lowercase())
        .collect();

    let mut steps: Vec<UndoStep> = Vec::new();
    let mut staged_map: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let mut counter = 0u32;

    for (src, _) in &plan {
        let src_key = src.to_string_lossy().to_ascii_lowercase();
        if dest_keys.contains(&src_key) {
            let tmp = loop {
                counter += 1;
                let cand = parent.join(format!("{TEMP_PREFIX}{}-{counter}", std::process::id()));
                if cand.symlink_metadata().is_err() {
                    break cand;
                }
            };
            if let Err(e) = fs::rename(src, &tmp) {
                return fail(&format!("Bulk rename staging failed: {e}"));
            }
            steps.push(UndoStep::Moved {
                from: src.clone(),
                to: tmp.clone(),
            });
            staged_map.insert(src.clone(), tmp);
        }
    }

    let mut ok = 0usize;
    for (src, dst) in &plan {
        let actual_src = staged_map.get(src).unwrap_or(src);
        if let Err(e) = fs::rename(actual_src, dst) {
            return (
                format!(
                    r#"{{"t":"error","where":"bulkrename","path":"{}","msg":"{}","mode":0}}"#,
                    escape(&win_to_flea(src)),
                    escape(&format!("Bulk rename failed: {e}"))
                ),
                (!steps.is_empty()).then_some(UndoEntry {
                    op: "bulkrename".into(),
                    steps,
                }),
            );
        }
        steps.push(UndoStep::Moved {
            from: actual_src.clone(),
            to: dst.clone(),
        });
        ok += 1;
    }

    (
        format!(r#"{{"t":"bulkrenamed","ok":{ok},"unchanged":{unchanged}}}"#),
        Some(UndoEntry {
            op: "bulkrename".into(),
            steps,
        }),
    )
}

pub fn valid_leaf_for_create(name: &str) -> bool {
    valid_windows_leaf(name)
}
