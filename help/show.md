show: put a file in front of a person

  pctl show <file|folder> [--open beside|tab] [--title "…"] [--note "…"]

- Plain show adds a `new` row and notice. --open beside opens next to your cell, keeping keyboard focus; tab opens a project tab. Pictures are cards.
- Show results and visual choices before asking; check the receipt. A chat link alone opens nothing. Showing a file again makes a new version.
- Keep files in the project; secret paths are refused. Workers send paths to their lead when the lead owns presentation.
- Artifacts retains records.
- `pctl show --list [--project P] [--kind document|page|image|pdf|other]`; --full adds details.
- Answer passage questions with `pctl show --answer <id> "<text>"`; retire results with `pctl show --done <id|path>`.
- HTML plans post `{type: "htmlplan-response", md: "<answer>"}` to their parent. Only the person's Send in the reader delivers to the session/run that showed the page.
- For relationships in explanations or architecture, show Markdown with a mermaid fence using --open beside. Bundled pele draws it; no CDN/tool install. Source stays available:

  ```mermaid
  flowchart LR
    A --> B
  ```
- Web document opening needs a running configured listener. HTML pages use [browser] open; see CLI.md and the packaged QUICKSTART.md.
- `pctl place <worker> --beside|--away` positions a worker.

More: pctl show --help
