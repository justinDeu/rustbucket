| name | calls | p99 |
|------|------:|----:|
| get  | 1200  | 3ms |
| put  | 310   | 9ms |

| Left | Center | Right |
|:-----|:------:|------:|
| a    | b      | c     |
| longer cell | mid | 1 |

| Feature | Description | Status |
|---------|-------------|--------|
| Streaming | Render Markdown while text arrives, keeping finished blocks stable and re-parsing only the tail | done |
| Tables | Aligned, width-aware tables whose cells wrap inside their column | done |
| `code` | **Bold** and *italic* inside cells, plus [links](https://example.com/a/very/long/path) | wip |

| 名前 | 説明 |
|------|------|
| 日本語 | 全角文字を含むセルは幅を正しく数える |
| emoji | 👍 and 👨‍👩‍👧 |

| a | b | c | d | e | f | g | h |
|---|---|---|---|---|---|---|---|
| 1 | 2 | 3 | 4 | 5 | 6 | 7 | 8 |

A pipe in a paragraph | is not a table.

| only | header |
|------|--------|
