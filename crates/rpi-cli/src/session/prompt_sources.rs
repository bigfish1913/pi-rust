//! System prompt sources shared by session startup and resource reload.

use std::path::Path;

use rpi_harness::context_files::ContextFile;
use rpi_harness::system_prompt::compose_system_prompt;

use crate::args::Args;
use crate::config::AgentHome;
use crate::resource_selection::ResolvedSelection;

pub(super) struct PromptSources {
    pub(super) base: String,
    pub(super) generated: bool,
    pub(super) append: Option<String>,
    pub(super) paths: Vec<String>,
}

impl PromptSources {
    /// Explicit arguments take precedence over discovered prompt files. Exact
    /// selections use their frozen instructions and skip ambient discovery.
    pub(super) fn resolve(
        home: &AgentHome,
        args: &Args,
        cwd: &Path,
        project_trusted: bool,
        selection: Option<&ResolvedSelection>,
        default_prompt: impl FnOnce() -> String,
    ) -> Self {
        let discover = project_trusted && selection.is_none();
        let mut context_paths = Vec::new();
        let mut generated = false;
        let base = match args.system_prompt.as_deref() {
            Some(input) => resolve_prompt_input(input, &mut context_paths),
            None => discover
                .then(|| home.discover_system_prompt_file(cwd, true))
                .flatten()
                .and_then(|path| read_prompt_source(&path, &mut context_paths))
                .unwrap_or_else(|| {
                    generated = true;
                    default_prompt()
                }),
        };
        let mut append_texts: Vec<_> = args
            .append_system_prompt
            .iter()
            .map(|input| resolve_prompt_input(input, &mut context_paths))
            .collect();
        if let Some(selected) = selection {
            if let Some(package) = selected
                .package
                .as_ref()
                .filter(|_| selected.package_commands.digest().is_some())
            {
                append_texts.push(format!(
                    "Installed agent package root: {}. Resolve references to the package's skills/, optional-skills/, instructions/, and commands/ against this installed root. Resolve workspace files and project scripts against the current working directory.",
                    package.root.display()
                ));
            }
            for (path, _, text) in &selected.instructions {
                append_texts.push(text.clone());
                context_paths.push(path.to_string_lossy().into_owned());
            }
        }
        if args.append_system_prompt.is_empty() && discover {
            if let Some(text) = home
                .discover_append_system_prompt_file(cwd)
                .and_then(|path| read_prompt_source(&path, &mut context_paths))
            {
                append_texts.push(text);
            }
        }
        Self {
            base,
            generated,
            append: (!append_texts.is_empty()).then(|| append_texts.join("\n\n")),
            paths: context_paths,
        }
    }

    pub(super) fn record_context_files(&mut self, files: &[ContextFile]) {
        self.paths.extend(
            files
                .iter()
                .map(|file| file.path.to_string_lossy().into_owned()),
        );
    }

    pub(super) fn compose(&self, context_block: &str) -> String {
        // The harness adds its own skill listing based on the active tools.
        compose_system_prompt(
            Some(&self.base),
            &[],
            (!context_block.is_empty()).then_some(context_block),
            self.append.as_deref(),
        )
    }
}

/// Resolve a CLI prompt argument as a readable file or literal text, like Pi.
fn resolve_prompt_input(input: &str, sources: &mut Vec<String>) -> String {
    let path = Path::new(input);
    if !path.is_file() {
        return input.to_owned();
    }
    read_prompt_source(path, sources).unwrap_or_else(|| input.to_owned())
}

/// Record provenance at the successful read, rather than rediscovering files
/// during rendering (which could report a shadowed or unreadable file).
fn read_prompt_source(path: &Path, sources: &mut Vec<String>) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    };
    let source = absolute.to_string_lossy().into_owned();
    if !sources.contains(&source) {
        sources.push(source);
    }
    Some(
        text.strip_prefix('\u{feff}')
            .map(str::to_owned)
            .unwrap_or(text),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_source_read_failures_and_literals_do_not_create_file_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("SYSTEM.md");
        let mut sources = Vec::new();
        assert!(read_prompt_source(&file, &mut sources).is_none());
        std::fs::write(&file, [0xff, 0xfe]).unwrap();
        assert!(read_prompt_source(&file, &mut sources).is_none());
        let unreadable = file.to_str().unwrap();
        assert_eq!(resolve_prompt_input(unreadable, &mut sources), unreadable);
        assert_eq!(
            resolve_prompt_input("literal instructions", &mut sources),
            "literal instructions"
        );
        assert!(sources.is_empty());
        std::fs::write(&file, "loaded instructions").unwrap();
        assert_eq!(
            read_prompt_source(&file, &mut sources).as_deref(),
            Some("loaded instructions")
        );
        assert!(read_prompt_source(&file, &mut sources).is_some());
        assert_eq!(sources, vec![file.to_string_lossy().into_owned()]);
    }
}
