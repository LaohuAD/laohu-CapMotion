use std::{fmt, fs::OpenOptions, io, path::Path};

use fs2::FileExt;

use crate::{ProjectConfiguration, RecordingMeta};

#[derive(Debug)]
pub enum ProjectTransactionError {
    Io(io::Error),
    RevisionConflict { expected: u64, actual: u64 },
    RevisionOverflow,
    Mutation(String),
}

impl fmt::Display for ProjectTransactionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(formatter),
            Self::RevisionConflict { expected, actual } => write!(
                formatter,
                "project revision conflict: expected {expected}, found {actual}"
            ),
            Self::RevisionOverflow => formatter.write_str("project revision overflow"),
            Self::Mutation(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ProjectTransactionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ProjectTransactionError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub fn mutate_project<F>(
    project_path: impl AsRef<Path>,
    expected_revision: u64,
    mutation: F,
) -> Result<ProjectConfiguration, ProjectTransactionError>
where
    F: FnOnce(&mut ProjectConfiguration) -> Result<(), String>,
{
    commit_project(project_path.as_ref(), expected_revision, mutation, None)
}

/// Clip imports prepare media outside the lock. Commit both indexes only if the
/// editor's acknowledged revision still matches after copying or transcoding.
pub fn commit_clip_append(
    meta: &RecordingMeta,
    replacement: ProjectConfiguration,
) -> Result<ProjectConfiguration, ProjectTransactionError> {
    commit_project(
        &meta.project_path,
        replacement.project_revision,
        move |project| {
            *project = replacement;
            Ok(())
        },
        Some(meta),
    )
}

fn commit_project(
    project_path: &Path,
    expected_revision: u64,
    mutation: impl FnOnce(&mut ProjectConfiguration) -> Result<(), String>,
    meta: Option<&RecordingMeta>,
) -> Result<ProjectConfiguration, ProjectTransactionError> {
    let lock_path = project_path.join(".project-config.lock");
    let lock_file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(lock_path)?;
    lock_file.lock_exclusive()?;

    let result = (|| {
        let mut project = ProjectConfiguration::load(project_path)?;
        if project.project_revision != expected_revision {
            return Err(ProjectTransactionError::RevisionConflict {
                expected: expected_revision,
                actual: project.project_revision,
            });
        }

        mutation(&mut project).map_err(ProjectTransactionError::Mutation)?;
        project.project_revision = project
            .project_revision
            .checked_add(1)
            .ok_or(ProjectTransactionError::RevisionOverflow)?;
        if let Some(meta) = meta {
            // Stage both copies before replacing metadata. Keep the lock through
            // rollback so a failed timeline write cannot undo a later import.
            let path = project_path.join("recording-meta.json");
            let backup = tempfile::NamedTempFile::new_in(project_path)?;
            std::fs::copy(&path, backup.path())?;
            let staged = tempfile::NamedTempFile::new_in(project_path)?;
            serde_json::to_writer_pretty(staged.as_file(), meta).map_err(io::Error::other)?;
            staged.persist(&path).map_err(|e| e.error)?;
            if let Err(error) = project.write(project_path) {
                if let Err(restore) = backup.persist(&path) {
                    let reason = restore.error;
                    let saved = restore.file.keep().map_err(|e| e.error)?.1;
                    return Err(ProjectTransactionError::Mutation(format!(
                        "{error}. Failed to restore recording metadata: {reason}. Original saved at {}",
                        saved.display()
                    )));
                }
                return Err(error.into());
            }
        } else {
            project.write(project_path)?;
        }
        Ok(project)
    })();

    lock_file.unlock()?;
    result
}

pub fn replace_project_configuration(
    project_path: impl AsRef<Path>,
    replacement: ProjectConfiguration,
) -> Result<ProjectConfiguration, ProjectTransactionError> {
    let expected_revision = replacement.project_revision;
    mutate_project(project_path, expected_revision, move |project| {
        *project = replacement;
        project.project_revision = expected_revision;
        Ok(())
    })
}
