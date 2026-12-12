//! Bounded metadata about resources already loaded by the native session.

use rpi_harness::agent_harness::AgentHarness;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

const MAX_PAGE_BYTES: usize = 32 * 1024;
const MAX_PAGE_ROWS: usize = 40;

struct Row<'a> {
    name: &'a str,
    description: Option<&'a str>,
    path: Option<&'a str>,
}

pub(crate) async fn page(
    harness: &AgentHarness,
    request: &Value,
    skill_commands_enabled: bool,
) -> Result<Value, String> {
    if request["group"] == "skills" && request["forCompletion"] == true && !skill_commands_enabled {
        return inventory_page(Vec::new(), request);
    }
    let loaded = harness
        .get_resources()
        .await
        .map_err(|error| error.to_string())?;
    let rows = match request["group"].as_str() {
        Some("files") => loaded
            .context_files
            .iter()
            .map(|path| Row {
                name: path,
                description: None,
                path: Some(path),
            })
            .collect(),
        Some("skills") => loaded
            .skills
            .iter()
            .flatten()
            .map(|skill| Row {
                name: &skill.name,
                description: Some(&skill.description),
                path: Some(&skill.file_path),
            })
            .collect(),
        Some("templates") => loaded
            .prompt_templates
            .iter()
            .flatten()
            .map(|template| Row {
                name: &template.name,
                description: template.description.as_deref(),
                path: None,
            })
            .collect(),
        _ => return Err("context inventory group must be files, skills, or templates".into()),
    };
    inventory_page(rows, request)
}

fn inventory_page(mut rows: Vec<Row<'_>>, request: &Value) -> Result<Value, String> {
    let query = request["query"].as_str().map(str::to_lowercase);
    rows.retain(|row| request["name"].as_str().is_none_or(|name| name == row.name));
    if request["forCompletion"] == true
        && matches!(request["group"].as_str(), Some("skills" | "templates"))
    {
        // Rank before paging. Description-only hits must not hide a skill on
        // a later page. Ordinary inventory search still includes descriptions.
        let query = query.as_deref().unwrap_or_default();
        let skills = request["group"] == "skills";
        let mut ranked: Vec<_> = rows
            .into_iter()
            .filter_map(|row| {
                let qualified;
                let command = if skills {
                    qualified = format!("skill:{}", row.name);
                    &qualified
                } else {
                    row.name
                };
                rpi_tui::autocomplete::slash_command_rank(query, command).map(|rank| (rank, row))
            })
            .collect();
        ranked.sort_by_key(|(rank, _)| *rank);
        rows = ranked.into_iter().map(|(_, row)| row).collect();
    } else {
        rows.retain(|row| {
            query.as_ref().is_none_or(|query| {
                row.name.to_lowercase().contains(query)
                    || row
                        .description
                        .is_some_and(|description| description.to_lowercase().contains(query))
            })
        });
    }
    let mut digest = Sha256::new();
    for row in &rows {
        for field in [Some(row.name), row.description, row.path] {
            let field = field.unwrap_or_default();
            digest.update(field.len().to_le_bytes());
            digest.update(field);
        }
    }
    let revision = format!("{:x}", digest.finalize());
    if request["revision"]
        .as_str()
        .is_some_and(|expected| expected != revision)
    {
        return Err("the loaded resource inventory changed; reopen it to continue".into());
    }
    let offset = request["offset"]
        .as_u64()
        .and_then(|offset| usize::try_from(offset).ok())
        .unwrap_or(0);
    if offset > rows.len() {
        return Err("invalid context inventory offset".into());
    }
    let limit = request["limit"]
        .as_u64()
        .unwrap_or(12)
        .clamp(1, MAX_PAGE_ROWS as u64) as usize;
    let mut used = 0;
    let mut items = Vec::new();
    for row in rows.iter().skip(offset).take(limit) {
        let description = row
            .description
            .map(|text| text.chars().take(240).collect::<String>());
        let value = json!({"name":row.name,"description":description,"path":row.path});
        let size = value.to_string().len() + 1;
        if used + size > MAX_PAGE_BYTES {
            if items.is_empty() {
                return Err("loaded resource metadata exceeds the page byte limit".into());
            }
            break;
        }
        used += size;
        items.push(value);
    }
    let end = offset + items.len();
    Ok(
        json!({"items":items,"revision":revision,"nextOffset":(end < rows.len()).then_some(end),
        "total":rows.len(),"promptSyntax":"resource-v1"}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(names: &[&'static str]) -> Vec<Row<'static>> {
        names
            .iter()
            .map(|name| Row {
                name,
                description: Some("fixture"),
                path: None,
            })
            .collect()
    }

    #[test]
    fn skill_completion_ranks_names_before_paging_without_changing_inventory_search() {
        let mut request = json!({"group":"skills","query":"fxr","limit":1,"forCompletion":true});
        let page = inventory_page(rows(&["another", "fixture"]), &request).unwrap();
        assert_eq!(page["items"][0]["name"], "fixture");
        request["query"] = json!("fixture");
        let page = inventory_page(rows(&["another", "fixture"]), &request).unwrap();
        assert_eq!(page["total"], 1);
        request["forCompletion"] = json!(false);
        assert_eq!(
            inventory_page(rows(&["another", "fixture"]), &request).unwrap()["total"],
            2
        );
    }

    #[test]
    fn pages_are_bounded_and_reject_a_changed_inventory() {
        let first = inventory_page(rows(&["one", "two"]), &json!({"limit":1})).unwrap();
        assert_eq!(first["items"][0]["name"], "one");
        let next = json!({"offset":first["nextOffset"],"revision":first["revision"]});
        let second = inventory_page(rows(&["one", "two"]), &next).unwrap();
        assert_eq!(second["items"][0]["name"], "two");
        assert!(second["nextOffset"].is_null());
        assert!(inventory_page(rows(&["zero", "two"]), &next).is_err());
    }
}
