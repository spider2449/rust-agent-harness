//! The workspace file browser and text editor for the local user.
//!
//! `GET /api/files?folder=&path=` lists one directory of a workspace folder
//! and `GET /api/files/content?folder=&path=` returns the start of one file
//! as text. `folder` is one of the workspace's folders (see
//! [`crate::workspace`]), the active one (the `sandbox` service's root) when
//! it is missing. Paths are relative to that folder and must stay inside it:
//! absolute paths, `..` and links leading outside are refused. A save names
//! the original folder explicitly, even if it was active. No tool can reach
//! these routes.

use std::path::{Component, Path, PathBuf};

use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use rah_api::sandbox::SANDBOX;
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{ApiError, ApiResult, AppState};

/// The most entries one directory listing returns.
const MAX_ENTRIES: usize = 2000;
/// The most bytes of a file one read returns.
const MAX_BYTES: u64 = 512 * 1024;
/// Two complete texts, each byte potentially escaped as \uXXXX, plus paths.
pub(crate) const MAX_SAVE_BODY: usize = 2 * 6 * MAX_BYTES as usize + 16 * 1024;
/// Never listed: Git's own data is not workspace content.
const HIDDEN: &[&str] = &[".git"];

#[derive(Deserialize)]
pub(crate) struct FileQuery {
    folder: Option<String>,
    path: Option<String>,
}

/// `{root, path, entries: [{name, path, dir}], truncated}`, folders first.
pub(crate) async fn list(
    State(shared): State<AppState>,
    Query(query): Query<FileQuery>,
) -> ApiResult {
    let root = crate::workspace::readable_folder(&shared, query.folder.as_deref()).await?;
    let relative = query.path.unwrap_or_default();
    let path = resolve(&root, &relative).await?;
    let mut reader = tokio::fs::read_dir(&path)
        .await
        .map_err(|error| bad_request(&relative, error))?;
    let mut entries = Vec::new();
    let mut truncated = false;
    while let Ok(Some(entry)) = reader.next_entry().await {
        let name = entry.file_name().to_string_lossy().into_owned();
        if HIDDEN.contains(&name.as_str()) {
            continue;
        }
        if entries.len() >= MAX_ENTRIES {
            truncated = true;
            break;
        }
        // Follows links, so a linked folder can be opened like any other.
        let dir = tokio::fs::metadata(entry.path())
            .await
            .is_ok_and(|metadata| metadata.is_dir());
        entries.push((dir, name));
    }
    entries.sort_by(|(a_dir, a), (b_dir, b)| {
        b_dir
            .cmp(a_dir)
            .then_with(|| a.to_lowercase().cmp(&b.to_lowercase()))
    });
    let base = normalize(&relative);
    let entries: Vec<_> = entries
        .into_iter()
        .map(|(dir, name)| {
            let path = if base.is_empty() {
                name.clone()
            } else {
                format!("{base}/{name}")
            };
            json!({ "name": name, "path": path, "dir": dir })
        })
        .collect();
    Ok(Json(json!({
        "root": crate::workspace::plain(&root),
        "path": base,
        "entries": entries,
        "truncated": truncated,
    })))
}

/// A preview can follow links inside the workspace and show lossy text.
/// Only a complete, lossless view of a writable file can be edited.
pub(crate) async fn content(
    State(shared): State<AppState>,
    Query(query): Query<FileQuery>,
) -> ApiResult {
    let root = crate::workspace::readable_folder(&shared, query.folder.as_deref()).await?;
    let relative = query.path.unwrap_or_default();
    let (path, metadata) = regular_file(&root, &relative).await?;
    let mut bytes = read_bytes(&path)
        .await
        .map_err(|error| bad_request(&relative, error))?;
    let truncated = metadata.len() > MAX_BYTES || bytes.len() as u64 > MAX_BYTES;
    bytes.truncate(MAX_BYTES as usize);
    let binary = bytes.contains(&0);
    let editable = !binary
        && !truncated
        && bytes.len() as u64 == metadata.len()
        && std::str::from_utf8(&bytes).is_ok()
        && writable(&root, &relative, &path, &metadata);
    let text = if binary {
        String::new()
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    Ok(Json(json!({
        "folder": crate::workspace::plain(&root),
        "path": normalize(&relative),
        "size": metadata.len(),
        "text": text,
        "truncated": truncated,
        "binary": binary,
        "editable": editable,
    })))
}

async fn regular_file(
    root: &Path,
    relative: &str,
) -> Result<(PathBuf, std::fs::Metadata), ApiError> {
    let path = resolve(root, relative).await?;
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|error| bad_request(relative, error))?;
    if !metadata.is_file() {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            format!("`{relative}` is not a file"),
        ));
    }
    Ok((path, metadata))
}

async fn read_bytes(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    tokio::fs::File::open(path)
        .await?
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    Ok(bytes)
}

/// Require the file's own name, excluding links, aliases and state directories.
fn writable(root: &Path, relative: &str, path: &Path, metadata: &std::fs::Metadata) -> bool {
    !metadata.permissions().readonly()
        && relative.trim() == relative
        && relative == normalize(relative)
        && root.join(relative) == path
        && relative.split('/').all(|part| {
            let name = part.trim_end_matches(['.', ' ']);
            !name.eq_ignore_ascii_case(".git") && !name.eq_ignore_ascii_case(".rah")
        })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SaveFile {
    folder: String,
    path: String,
    original: String,
    text: String,
}

/// Keep the original file intact if staging or validation fails.
struct Staged(PathBuf);

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn stage(path: &Path, text: &str, _metadata: &std::fs::Metadata) -> std::io::Result<Staged> {
    let temporary = path.with_file_name(format!(".rah-edit-{}.tmp", uuid::Uuid::new_v4()));
    let mut options = tokio::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    options.mode(0o600);
    let mut file = options.open(&temporary).await?;
    let staged = Staged(temporary);
    file.write_all(text.as_bytes()).await?;
    file.flush().await?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = _metadata.permissions().mode() & 0o777;
        file.set_permissions(std::fs::Permissions::from_mode(mode))
            .await?;
    }
    file.sync_all().await?;
    Ok(staged)
}

/// Serialize saves with other browser saves and workspace changes. Compare
/// exact bytes just before replacement, including the BOM and line endings.
pub(crate) async fn save(State(shared): State<AppState>, Json(edit): Json<SaveFile>) -> ApiResult {
    if [&edit.original, &edit.text]
        .iter()
        .any(|text| text.len() as u64 > MAX_BYTES || text.contains('\0'))
    {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "Only UTF-8 text up to 512 KiB without NUL bytes can be saved.".into(),
        ));
    }
    let _switch = shared.workspace_switch.lock().await;
    let root = crate::workspace::readable_folder(&shared, Some(&edit.folder)).await?;
    if edit.folder != crate::workspace::plain(&root) {
        return Err(outside(&edit.path));
    }
    let (path, metadata) = regular_file(&root, &edit.path).await?;
    if !writable(&root, &edit.path, &path, &metadata) {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "This file is read-only.".into(),
        ));
    }
    let io_error = |error| bad_request(&edit.path, error);
    let staged = stage(&path, &edit.text, &metadata)
        .await
        .map_err(io_error)?;
    let (current, metadata) = regular_file(&root, &edit.path).await?;
    if current != path
        || metadata.permissions().readonly()
        || metadata.len() != edit.original.len() as u64
        || read_bytes(&path).await.map_err(io_error)? != edit.original.as_bytes()
    {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "File changed on disk. Copy your edits before discarding them to reload.".into(),
        ));
    }
    tokio::fs::rename(&staged.0, &path)
        .await
        .map_err(io_error)?;
    Ok(Json(json!({ "size": edit.text.len() })))
}

pub(crate) async fn workspace_root(shared: &AppState) -> Result<PathBuf, ApiError> {
    let root = shared
        .kernel
        .get(SANDBOX)
        .and_then(|sandbox| sandbox.root())
        .ok_or_else(|| {
            ApiError(
                StatusCode::SERVICE_UNAVAILABLE,
                "no workspace folder is set (no `sandbox` service)".into(),
            )
        })?;
    tokio::fs::canonicalize(&root).await.map_err(|error| {
        ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("the workspace `{}`: {error}", root.display()),
        )
    })
}

/// The canonical path of `relative` inside `root` (itself canonical).
async fn resolve(root: &Path, relative: &str) -> Result<PathBuf, ApiError> {
    let joined = root.join(checked(relative)?);
    let path = tokio::fs::canonicalize(&joined)
        .await
        .map_err(|error| bad_request(relative, error))?;
    // A link may still lead outside the workspace.
    if !path.starts_with(root) {
        return Err(outside(relative));
    }
    Ok(path)
}

/// `relative` as a path of plain names: no root, drive, stream (`:`), `.`
/// or `..`. Both separators count on every platform, so a path means the
/// same everywhere.
pub(crate) fn checked(relative: &str) -> Result<PathBuf, ApiError> {
    let trimmed = relative.trim();
    if trimmed.starts_with(['/', '\\']) {
        return Err(outside(relative));
    }
    let mut path = PathBuf::new();
    for part in trimmed.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => return Err(outside(relative)),
            name if name.contains(':') => return Err(outside(relative)),
            name => {
                // A part the platform still reads as more than a name.
                if !matches!(
                    Path::new(name).components().collect::<Vec<_>>()[..],
                    [Component::Normal(_)]
                ) {
                    return Err(outside(relative));
                }
                path.push(name);
            }
        }
    }
    Ok(path)
}

/// A relative path as the UI shows it: `/`-separated, without empty parts.
fn normalize(relative: &str) -> String {
    relative
        .split(['/', '\\'])
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/")
}

fn outside(relative: &str) -> ApiError {
    ApiError(
        StatusCode::BAD_REQUEST,
        format!("`{relative}` is not inside the workspace"),
    )
}

fn bad_request(relative: &str, error: std::io::Error) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, format!("`{relative}`: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_relative_names_are_accepted() {
        assert_eq!(checked("").ok(), Some(PathBuf::new()));
        assert_eq!(
            checked("src/./lib.rs").ok(),
            Some(Path::new("src").join("lib.rs"))
        );
        for refused in [
            "..",
            "src/../../x",
            "/etc/passwd",
            r"C:\Windows",
            r"\\server\share",
        ] {
            assert!(checked(refused).is_err(), "{refused}");
        }
    }

    #[test]
    fn paths_are_shown_with_forward_slashes() {
        assert_eq!(normalize(r"src\ui/./app.js"), "src/ui/app.js");
        assert_eq!(normalize("/"), "");
    }
}
