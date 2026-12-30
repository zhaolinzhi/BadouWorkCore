//! Text block injected ahead of the user message when a turn asks for extra
//! skills via `inject_skills`.
//!
//! A conversation's `extra.skills` snapshot is frozen at creation time (see
//! `skill_snapshot.rs`), so a skill imported *after* the conversation was
//! created is not part of the session's skill index and the agent would never
//! learn about it. `inject_skills` is the per-turn escape hatch: the caller
//! names the skills, and this module renders them into the agent-facing
//! message so the agent receives their instructions directly.
//!
//! The marker shape matches the one the response middleware emits for
//! `[LOAD_SKILL: name]` requests (`response_middleware.rs`), so the agent sees
//! one consistent "here is a skill" shape no matter who asked for it.

use crate::skill_resolver::LoadedAgentSkill;

/// Renders one skill as an injectable block.
///
/// The directory is included because skills routinely point at sibling files
/// (`references/*.md`); without the path the agent cannot resolve them.
fn render_skill_block(skill: &LoadedAgentSkill) -> String {
    let mut block = format!("[Skill: {}]", skill.name);
    if let Some(path) = skill.path.as_deref().filter(|p| !p.trim().is_empty()) {
        block.push_str(&format!("\nPath: {}", path));
    }
    block.push('\n');
    block.push_str(&skill.body);
    block
}

/// Build the combined injection block for the given skills.
///
/// Returns an empty string when there is nothing to inject, so callers can
/// treat "no skills" and "empty skill content" the same way.
pub fn build_skill_injection_block(skills: &[LoadedAgentSkill]) -> String {
    skills
        .iter()
        .filter(|skill| !skill.body.trim().is_empty())
        .map(render_skill_block)
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Prepend the skill block to the agent-facing message content.
///
/// The persisted user message keeps the original text — only the copy handed
/// to the agent carries the injected skills.
pub fn prepend_skill_injection(content: &str, skills: &[LoadedAgentSkill]) -> String {
    let block = build_skill_injection_block(skills);
    if block.is_empty() {
        return content.to_owned();
    }
    if content.trim().is_empty() {
        return block;
    }
    format!("{}\n\n{}", block, content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(name: &str, body: &str, path: Option<&str>) -> LoadedAgentSkill {
        LoadedAgentSkill {
            name: name.to_owned(),
            body: body.to_owned(),
            path: path.map(|p| p.to_owned()),
        }
    }

    #[test]
    fn empty_skill_list_yields_empty_block() {
        assert_eq!(build_skill_injection_block(&[]), "");
    }

    #[test]
    fn block_contains_name_path_and_body() {
        let block = build_skill_injection_block(&[skill("browser-skill", "Body text", Some("/skills/browser-skill"))]);
        assert_eq!(block, "[Skill: browser-skill]\nPath: /skills/browser-skill\nBody text");
    }

    #[test]
    fn block_without_path_omits_path_line() {
        let block = build_skill_injection_block(&[skill("plain", "Body text", None)]);
        assert_eq!(block, "[Skill: plain]\nBody text");
    }

    #[test]
    fn blank_path_is_treated_as_absent() {
        let block = build_skill_injection_block(&[skill("plain", "Body text", Some("   "))]);
        assert_eq!(block, "[Skill: plain]\nBody text");
    }

    #[test]
    fn empty_body_is_skipped() {
        let block = build_skill_injection_block(&[skill("empty", "   ", Some("/skills/empty"))]);
        assert_eq!(block, "");
    }

    #[test]
    fn multiple_skills_are_joined_with_a_blank_line() {
        let block = build_skill_injection_block(&[skill("a", "A body", None), skill("b", "B body", None)]);
        assert_eq!(block, "[Skill: a]\nA body\n\n[Skill: b]\nB body");
    }

    #[test]
    fn prepend_keeps_content_after_the_block() {
        let merged = prepend_skill_injection("Do the thing", &[skill("a", "A body", None)]);
        assert_eq!(merged, "[Skill: a]\nA body\n\nDo the thing");
    }

    #[test]
    fn prepend_without_skills_returns_content_unchanged() {
        assert_eq!(prepend_skill_injection("Do the thing", &[]), "Do the thing");
    }

    #[test]
    fn prepend_with_empty_content_returns_only_the_block() {
        let merged = prepend_skill_injection("   ", &[skill("a", "A body", None)]);
        assert_eq!(merged, "[Skill: a]\nA body");
    }
}
