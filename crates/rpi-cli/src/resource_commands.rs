#![allow(dead_code)]

//! Resource-backed slash commands shared by terminal and RPC discovery.

use rpi_harness::types::AgentHarnessResources;

#[derive(Default)]
pub(crate) struct ResourceCommandEntries {
    pub templates: Vec<(String, String)>,
    pub skills: Vec<(String, String)>,
}

/// Completion-ready resource commands: entries already rewritten to their
/// invocable slash-command form (pi's `/skill:<name>` syntax for skills).
pub(crate) struct ResourceCompletionEntries {
    pub templates: Vec<(String, String)>,
    pub skills: Vec<(String, String)>,
}

/// Completion view of [`resource_command_entries`]: skills are rewritten from
/// the discovery `skill:<name>` key to the invocable `/skill:<name>` command
/// while templates keep their bare names (the caller adds the `/` prefix).
/// `disable_model_invocation` limits model selection, not explicit skill use.
pub(crate) fn resource_completion_entries(
    resources: &AgentHarnessResources,
) -> ResourceCompletionEntries {
    let ResourceCommandEntries { templates, skills } = resource_command_entries(resources);
    ResourceCompletionEntries {
        templates,
        skills: skills
            .into_iter()
            .map(|(name, description)| {
                (format!("/{}", name), description) // `skill:<name>` -> `/skill:<name>`
            })
            .collect(),
    }
}

/// Enumerate the current resource snapshot without presentation settings.
/// `disable_model_invocation` limits model selection, not explicit skill use.
pub(crate) fn resource_command_entries(
    resources: &AgentHarnessResources,
) -> ResourceCommandEntries {
    ResourceCommandEntries {
        templates: resources
            .prompt_templates
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|template| {
                (
                    template.name.clone(),
                    template
                        .description
                        .clone()
                        .unwrap_or_else(|| "Expand prompt template".into()),
                )
            })
            .collect(),
        skills: resources
            .skills
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|skill| (format!("skill:{}", skill.name), skill.description.clone()))
            .collect(),
    }
}
