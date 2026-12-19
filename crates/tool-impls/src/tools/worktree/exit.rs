//! `exit_worktree` tool — exits a worktree session and restores original working directory.

use async_trait::async_trait;
use serde_json::{Value, json};

use codesmith_tools::{ApprovalRequirement, ToolCapability, ToolError, ToolResult, required_str};

use codesmith_agent_runtime::tools::spec::{ToolContext, ToolSpec};

use super::{
    SharedWorktreeSessionState, cleanup_worktree, count_worktree_changes, find_canonical_git_root,
};

pub struct ExitWorktreeTool {
    worktree_state: SharedWorktreeSessionState,
}

impl ExitWorktreeTool {
    pub fn new(worktree_state: SharedWorktreeSessionState) -> Self {
        Self { worktree_state }
    }

    /// Compare-and-clear: only reset when the tracked worktree is still
    /// the one this exit read. The old unconditional clear could wipe a
    /// NEW session's fields when a concurrent `enter_worktree` landed
    /// between the read and the clear — orphaning a live worktree — and
    /// two concurrent exits could both pass the active check.
    fn clear_session_if_same(&self, entered_path: &std::path::Path) {
        let mut state = self
            .worktree_state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if state.worktree_path.as_deref() != Some(entered_path) {
            return; // a different session owns the state now — leave it
        }
        state.active = false;
        state.worktree_path = None;
        state.worktree_branch = None;
        state.worktree_name = None;
        state.original_cwd = None;
        state.original_head_commit = None;
        state.session_id = None;
    }
}

#[async_trait]
impl ToolSpec for ExitWorktreeTool {
    fn name(&self) -> &str {
        "exit_worktree"
    }

    fn description(&self) -> &str {
        "Exits a worktree session created by enter_worktree and restores the \
         original working directory. Choose 'keep' to preserve the worktree \
         files on disk, or 'remove' to delete both the worktree directory and \
         branch. If the worktree has uncommitted changes or new commits, \
         'remove' requires discard_changes=true as confirmation — otherwise \
         the tool refuses to prevent accidental data loss. This tool only \
         operates on worktrees created by enter_worktree in the current session."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["keep", "remove"],
                    "description": "\"keep\" leaves the worktree and branch on disk; \"remove\" deletes both."
                },
                "discard_changes": {
                    "type": "boolean",
                    "description": "Required true when action is \"remove\" and the worktree has uncommitted files or unmerged commits. The tool will refuse and list them otherwise."
                }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::WritesFiles]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let action = required_str(&input, "action")?;
        if action != "keep" && action != "remove" {
            return Err(ToolError::execution_failed(format!(
                "Invalid action \"{action}\". Must be \"keep\" or \"remove\"."
            )));
        }
        let discard_changes =
            codesmith_agent_runtime::tools::spec::optional_bool(&input, "discard_changes", false)?;

        // 1. Check if worktree session is active
        let (worktree_path, worktree_branch, original_head_commit) = {
            let state = self
                .worktree_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !state.active {
                return Ok(ToolResult::success(
                    "No-op: there is no active enter_worktree session to exit. \
                     This tool only operates on worktrees created by enter_worktree \
                     in the current session. No filesystem changes were made.",
                ));
            }
            // Fail loud on a broken invariant instead of defaulting to "":
            // an empty path would run git against "" and still delete the
            // branch while reporting success.
            let Some(worktree_path) = state.worktree_path.clone() else {
                return Err(ToolError::execution_failed(
                    "Active worktree session is missing its worktree path; refusing to exit.",
                ));
            };
            // `state.original_cwd` is deliberately not read: the engine
            // folds the session cwd back to the workspace root after the
            // turn, so the pre-enter directory is not where the session
            // lands and must not be promised to the user.
            (
                worktree_path,
                state.worktree_branch.clone(),
                state.original_head_commit.clone(),
            )
        };

        // 2. Safety check for "remove" action
        if action == "remove" && !discard_changes {
            // Git subprocesses: on the blocking pool, off the async
            // executor (the same reason `enter_worktree` gives).
            let summary = {
                let (path, baseline) = (worktree_path.clone(), original_head_commit.clone());
                tokio::task::spawn_blocking(move || count_worktree_changes(&path, &baseline))
                    .await
                    .map_err(|e| {
                        ToolError::execution_failed(format!("worktree check task failed: {e}"))
                    })?
            };
            match summary {
                None => {
                    // Fail-closed: can't determine state, refuse
                    return Ok(ToolResult::success(format!(
                        "Could not verify worktree state at {}. \
                             Refusing to remove without explicit confirmation. \
                             Re-invoke with discard_changes: true to proceed — \
                             or use action: \"keep\" to preserve the worktree.",
                        worktree_path.display()
                    )));
                }
                Some(s) if s.changed_files > 0 || s.commits > 0 => {
                    let parts: Vec<String> = Vec::new();
                    let mut parts = parts;
                    if s.changed_files > 0 {
                        let file_word = if s.changed_files == 1 {
                            "file"
                        } else {
                            "files"
                        };
                        parts.push(format!("{} uncommitted {}", s.changed_files, file_word));
                    }
                    if s.commits > 0 {
                        let commit_word = if s.commits == 1 { "commit" } else { "commits" };
                        let branch_note = worktree_branch
                            .as_deref()
                            .map(|b| format!(" on {b}"))
                            .unwrap_or_default();
                        parts.push(format!("{} {}{}", s.commits, commit_word, branch_note));
                    }
                    return Ok(ToolResult::success(format!(
                        "Worktree has {}. Removing will discard this work permanently. \
                             Confirm with the user, then re-invoke with discard_changes: true — \
                             or use action: \"keep\" to preserve the worktree.",
                        parts.join(" and ")
                    )));
                }
                _ => {} // No changes, safe to proceed
            }
        }

        // 3. Perform action
        if action == "keep" {
            // Clear state but keep files on disk — conditionally, so a
            // concurrent enter that landed between our read and this clear
            // keeps its own state.
            self.clear_session_if_same(&worktree_path);

            let branch_info = worktree_branch
                .as_deref()
                .map(|b| format!(" on branch {b}"))
                .unwrap_or_default();

            // The engine folds the session cwd back to the workspace root
            // after a turn with no worktree active, not to the directory
            // the model had `cd`'d into before entering.
            return Ok(ToolResult::success(format!(
                "Exited worktree. Your work is preserved at {}{}. \
                     Session is now back in {}.",
                worktree_path.display(),
                branch_info,
                context.workspace.display()
            )));
        }

        // action == "remove"
        // `git worktree remove` deletes the whole checkout — seconds on a
        // built tree — and the root lookup is a git call too: both on the
        // blocking pool. What git could not remove comes back with it.
        let leftovers = {
            let (worktree_path, worktree_branch, workspace) = (
                worktree_path.clone(),
                worktree_branch.clone(),
                context.workspace.clone(),
            );
            tokio::task::spawn_blocking(move || {
                let git_root =
                    find_canonical_git_root(&workspace).unwrap_or_else(|| workspace.clone());
                cleanup_worktree(&worktree_path, &worktree_branch, &git_root)
            })
            .await
            .map_err(|e| {
                ToolError::execution_failed(format!("worktree cleanup task failed: {e}"))
            })?
        }?;

        // Clear state — conditionally (same compare-and-clear rationale).
        self.clear_session_if_same(&worktree_path);

        if leftovers.is_empty() {
            Ok(ToolResult::success(format!(
                "Exited and removed worktree at {}. Session is now back in {}.",
                worktree_path.display(),
                context.workspace.display()
            )))
        } else {
            // The session left the worktree, but git left part of it on
            // disk: say what remains instead of reporting a clean removal.
            Ok(ToolResult::error(format!(
                "Exited worktree at {}, but git left things behind — remove them \
                 manually: {}. Session is now back in {}.",
                worktree_path.display(),
                leftovers.join("; "),
                context.workspace.display()
            )))
        }
    }
}
