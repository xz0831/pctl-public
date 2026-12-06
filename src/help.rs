//! `pctl help`: the topics an agent reads when the skill's core is not enough. One short file each
//! in `help/`, compiled in; `tests/context_budget_integration.py` caps their sizes and checks that
//! the flags they name exist.
const TOPICS: [&str; 10] = [
    include_str!("../help/start.md"),
    include_str!("../help/wait.md"),
    include_str!("../help/close.md"),
    include_str!("../help/notes.md"),
    include_str!("../help/show.md"),
    include_str!("../help/worktree.md"),
    include_str!("../help/machines.md"),
    include_str!("../help/status.md"),
    include_str!("../help/msg.md"),
    include_str!("../help/team.md"),
];

/// The name and the one-line description: the first line of a topic reads `name: description`.
fn title(text: &str) -> (&str, &str) {
    text.lines()
        .next()
        .and_then(|l| l.split_once(": "))
        .unwrap_or_default()
}

/// What `pctl help` prints: each topic on a line.
pub fn list() -> String {
    let mut out = String::from("pctl help <topic>\n\n");
    for text in TOPICS {
        let (name, what) = title(text);
        out.push_str(&format!("  {name:<9} {what}\n"));
    }
    out.push_str("\nCommands and their options: pctl --help, pctl <command> --help.\n");
    out
}

/// The text of a topic, without its first (title) line.
pub fn topic(name: &str) -> Option<&'static str> {
    TOPICS.iter().find(|t| title(t).0 == name).map(|t| {
        t.split_once('\n')
            .map_or("", |(_, rest)| rest.trim_start_matches('\n'))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_topic_has_a_name_a_description_and_a_body() {
        let mut seen = std::collections::HashSet::new();
        for text in TOPICS {
            let (name, what) = title(text);
            assert!(!name.is_empty() && !what.is_empty(), "{text:.40}");
            assert!(seen.insert(name), "{name} twice");
            assert!(topic(name).is_some_and(|b| b.len() > 100), "{name}");
        }
        assert!(list().contains("  start "));
        assert!(topic("nothing").is_none());
    }
}
