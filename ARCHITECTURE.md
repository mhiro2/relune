# Architecture

How Relune is structured: crate boundaries, data flow, and rules for keeping the CLI and WASM targets aligned.

---

## Table of contents

1. [Goals and constraints](#1-goals-and-constraints)
2. [Layers and crates](#2-layers-and-crates)
3. [Request pipeline](#3-request-pipeline)
4. [Domain model (core)](#4-domain-model-core)
5. [Dependency rules](#5-dependency-rules)
6. [Input adapters](#6-input-adapters)
7. [Output adapters](#7-output-adapters)
8. [Configuration](#8-configuration)
9. [Diagnostics](#9-diagnostics)
10. [Layout](#10-layout)
11. [Rendering](#11-rendering)
12. [WASM boundary](#12-wasm-boundary)
13. [CLI](#13-cli)
14. [Security notes](#14-security-notes)
15. [Product evolution](#15-product-evolution)
16. [Checklist for new work](#16-checklist-for-new-work)

---

## 1. Goals and constraints

Relune is a **reusable schema graph engine** with multiple delivery surfaces (CLI, WASM).

**Central constraint:** domain and pipeline logic must stay **target-agnostic**. No `std::fs` in core crates, no `wasm-bindgen` below the WASM crate, no ad-hoc DB drivers outside introspection. This leads to three design rules:

1. **Explicit intermediate models** — schema → graph → layout → render, each testable in isolation
2. **Thin surfaces** — CLI and WASM deserialize requests, call `relune-app`, and serialize results
3. **DTO-style boundaries** — public APIs expose Relune-owned types, not parser ASTs or `petgraph` internals

---

## 2. Layers and crates

```text
┌──────────────────────────────────────────────────────────┐
│ Surfaces                                                 │
│   relune-cli              relune-wasm                    │
└────────────────────────────┬─────────────────────────────┘
                             │
                             ▼
┌──────────────────────────────────────────────────────────┐
│ Application                                              │
│   relune-app — validation, config merge, orchestration   │
└────────────────────────────┬─────────────────────────────┘
                             │
         ┌───────────────────┼───────────────────┐
         ▼                   ▼                   ▼
┌──────────────────┐ ┌──────────────────┐ ┌──────────────────┐
│ Domain / logic   │ │ Input            │ │ Output           │
│ relune-core      │ │ relune-parser-   │ │ relune-render-   │
│ relune-layout    │ │   sql            │ │   theme          │
│                  │ │ relune-introspect│ │ relune-render-   │
│                  │ │                  │ │   svg / html     │
└──────────────────┘ └──────────────────┘ └──────────────────┘
```

| Crate | Role |
|-------|------|
| `relune-core` | Normalized schema model, graph construction, filters, lint, diff, review, shared types |
| `relune-layout` | Hierarchical and force-directed layout, edge routing, overlay annotations, text diagram export (Mermaid, D2, DOT), node card metrics shared with renderers (`metrics`) |
| `relune-parser-sql` | DDL → `Schema` (PostgreSQL, MySQL, SQLite; auto-detection) |
| `relune-introspect` | Live DB metadata → `Schema` (PostgreSQL, MySQL/MariaDB, SQLite; native builds only) |
| `relune-render-theme` | Shared theme palette and render-facing theme DTOs used by SVG and HTML renderers |
| `relune-render-svg` | Layout → SVG string |
| `relune-render-html` | Layout → self-contained HTML + embedded SVG + viewer scripts |
| `relune-app` | Use-cases: parse/introspect, render, doc, export, lint, diff, review wiring |
| `relune-cli` | Args, config TOML, stdin/stdout/files, exit codes |
| `relune-wasm` | `wasm-bindgen` façade, JSON in/out |
| `relune-testkit` | Shared test helpers (tests only) |

Repository layout (abbreviated):

```text
crates/
  relune-core/ relune-layout/ relune-parser-sql/ relune-introspect/
  relune-render-theme/ relune-render-svg/ relune-render-html/
  relune-app/ relune-cli/ relune-wasm/ relune-testkit/
fixtures/          # golden inputs and snapshots
docs/              # user-facing guides
```

---

## 3. Request pipeline

### Native CLI

```text
SQL file | SQL text | schema JSON | db URL  +  optional relune.toml
    → relune-cli (I/O, load config)
    → relune-app (choose adapter, build pipeline)
    → Schema → graph → layout → (+ optional overlay) → SVG | HTML | Markdown | JSON | diagram text
    → file or stdout
```

### WASM

```text
SQL text | schema JSON | options (from JS)
    → relune-wasm
    → relune-app (same pipeline where applicable)
    → string/JSON result to JS
```

Introspection and filesystem access stay on the **native** side; WASM uses in-memory inputs.

---

## 4. Domain model (core)

Types live in `relune-core` (see `model.rs`, `graph.rs`, and related modules).

**`Schema`** — Top-level container: `tables`, `views`, `enums`. Supports `validate()` for structural consistency. Each `ValidationError` has a kind: `Identity` (empty or duplicate table, view, enum, column, enum value, or `stable_id`) or `Consistency` (FK / index references to missing tables or columns, arity mismatches, empty data types). `diff` and `review` key objects by name and `stable_id`, so they fail with `AppError::InvalidSchema` on identity errors unless `allow_invalid_schema` is set; consistency errors are always reported as `SCHEMA004` warnings, since review rules analyze dangling references. Other commands report every validation error as a warning.

**`Table`** — `TableId`, `stable_id`, optional `schema_name`, `name`, `columns`, `foreign_keys`, `indexes`, optional `comment`.

**`Column`** — `ColumnId`, `name`, `data_type`, `nullable`, `is_primary_key`, optional `comment`, optional `enum_values` for inline enum/set types (e.g. MySQL `ENUM('a','b')`).

**`ForeignKey`** — Optional constraint `name`, `from_columns`, `to_table`, `to_columns`, `on_delete` / `on_update` (`ReferentialAction`).

**`View`** — Parsed and introspected across all three dialects. Stored with the original SQL definition.

**`Enum`** — PostgreSQL uses named enum types (`CREATE TYPE ... AS ENUM`). MySQL has no schema-level enum type; SQL parsing stores inline `ENUM(...)` / `SET(...)` definitions on `Column.enum_values` rather than synthesizing schema-level enum entries (recovered regardless of the resolved dialect, so a misclassified dump keeps its values). Live MySQL introspection currently still lifts inline enum/set column types into `Schema.enums`. SQLite does not contribute enum metadata.

**Identifier normalization** — All schema, table, and column identifiers are normalized to lowercase on input (`normalize_identifier`), and downstream matching (diff, foreign-key resolution, graph construction) is case-insensitive throughout. This is a deliberate simplification, not full SQL quoting semantics: quoted identifiers do not retain their original case, so `"User"` and `"user"` collapse to the same name and only one survives. Treat identifier casing as non-significant when feeding schemas into Relune.

**Qualified names and stable IDs** — `stable_id` and `qualified_name()` are both produced by `qualified_identifier`, which joins `schema.name` and double-quotes any component containing `.` or `"` (doubling embedded quotes). Every distinct `(schema, name)` pair therefore maps to a distinct string: the unqualified table `"a.b"` gets `"a.b"` while table `b` in schema `a` gets `a.b`. `Schema::validate()` additionally reports duplicate `stable_id`s.

**Default-schema alignment** — Unqualified DDL parses into objects with `schema_name = None`, while introspection always records the owning schema (`public.users`, `main.users`, or the connected MySQL database). Before comparing, `diff` and `review` call `align_default_schema`, which rewrites objects in the default schema as unqualified on both sides so they match by `stable_id` instead of showing up as removed + added. Each side strips the default schema of its own resolved dialect: `public` for PostgreSQL, `main` for SQLite, and for MySQL the single schema shared by every object (the connected database). Schema-JSON inputs carry no dialect and strip the other side's default. Alignment is skipped when neither side has an unqualified table, view, or enum, so fully qualified inputs keep their names. An object stays qualified when its side already has an unqualified homonym, and a table stays qualified when a foreign key from another schema references it explicitly while that schema owns a same-name table (the unqualified reference would resolve to the homonym first).

**Constraint matching in diff** — Tables are paired by `stable_id`, and each `TableDiff` carries it so consumers can locate both sides of a renamed table. Within a table, foreign keys, indexes, and `CHECK`s are matched by name (or by their shape when unnamed); leftovers are then paired by shape when at least one side is unnamed, so an unnamed DDL constraint matches the name the database generated for it. Index predicates, expression keys, and `CHECK` expressions compare with keyword case ignored but quoted literals kept.

**Derived artifacts** flow through the pipeline:

- **Graph** — nodes and edges with stable identities (input to layout)
- **Positioned graph** — coordinates and edge paths (output of layout)
- **Render primitives** — boxes, paths, labels, grouping (consumed by SVG/HTML renderers)

---

## 5. Dependency rules

```text
relune-cli  ──► relune-app ──► relune-core
                  │    ├── relune-layout
                  │    ├── relune-parser-sql
                  │    ├── relune-introspect   (native)
                  │    ├── relune-render-theme
                  │    ├── relune-render-svg
                  │    └── relune-render-html
relune-wasm ───► relune-app
```

- **`relune-core`** must not depend on CLI, WASM, renderers, or parsers.
- **`relune-layout`** depends on `relune-core` (not the reverse).
- **`relune-render-theme`** is the shared palette layer for renderers.
- **`relune-render-*`** may depend on `relune-core`, layout outputs, and `relune-render-theme`.
- **`relune-app`** composes adapters; avoid duplicating domain rules that belong in core or layout.
- **`relune-testkit`** is for tests; it must not become a default production dependency of shipped crates.

The boundary itself is unchanged, but `run_rules` now takes an `EffectiveDialect` argument so dialect-scoped rules dispatch from `relune-core` while CLI / WASM keep the request DTO surface.

---

## 6. Input adapters

Supported paths into a `Schema`:

| Source | Crate / module |
|--------|----------------|
| SQL DDL string or file | `relune-parser-sql` |
| Normalized schema JSON | Deserialized directly into `relune-core` types; FK `on_delete` / `on_update` use the SQL spelling (`CASCADE`, `SET NULL`) and an unknown action fails the import |
| Live database | `relune-introspect` (PostgreSQL, MySQL/MariaDB, SQLite) |

`relune-app` selects the adapter from the request (CLI or WASM DTO). Parsing is **pure text**; introspection uses **read-only** metadata queries. PostgreSQL/MySQL/MariaDB introspection applies a default 30 second per-statement deadline, and remote TCP connections default to verifying TLS (PostgreSQL `verify-full`, MySQL/MariaDB `verify-identity`) — set `sslmode=require` / `ssl-mode=required` in the URL to keep encryption while accepting self-signed clusters. Connection acquisition (including the initial TCP/TLS connect) is bounded by a 30 second acquire timeout, and the entire catalog fetch is bounded by an overall introspection deadline (default 600 seconds, overridable with `RELUNE_DB_INTROSPECTION_TIMEOUT_SECS`) so backends without an enforceable per-statement deadline — SQLite, or MySQL servers that cannot set a session timeout — still complete in bounded time. Native file-backed SQL and schema JSON inputs are size-limited before reading.

`relune-parser-sql` reads DDL with sqlparser and fills in the PostgreSQL rules its dialect leaves out (module `postgres`): string literals continued across a newline are joined into one constant (with `--` comments allowed between them, block comments not, and the continuation read from the source in its head's mode, so an `E'...'` continuation ends where the server ends it even around `\'`, `E'...'` / `U&'...'` escapes and `B'...'` / `X'...'` digits carry over), `U&'...'` constants take the escape character of their `UESCAPE` clause, and `COMMENT ON` is parsed with PostgreSQL's grammar, so every object kind and text form `pg_dump` writes (routine signatures, `CONSTRAINT c ON t`, dollar quoting) is read. Table and column comments reach the schema; comments on other objects become `PARSE002` warnings rather than parse errors. Schema parsing and migration parsing share this tokenizer. In every dialect a tokenizer error ends the readable input rather than discarding it: the statements before the last `;` ahead of the error are still parsed, and the rest is one `PARSE001` error (or one unanalyzable migration statement).

Property tests feed arbitrary text, keyword soup, and mutated DDL to the parser in every dialect, and generated schema JSON documents to import, lint, diff, and review: none may panic, every schema the parser produces must survive the schema JSON round trip unchanged, and diffing two schemas the other way round must mirror every addition, removal, and change count. Smaller property tests pin the hand-written helpers behind them: database URL masking never echoes userinfo or secret query values, even with raw separators in the password; XML, `<script>` JSON, and Markdown escaping parse back to their input without opening markup; table-name globs agree with a naive recursive matcher; SQL case folding leaves quoted text alone; and focus extraction keeps exactly the tables within the requested depth and the edges between them.

SQL recovery is statement by statement: a statement the grammar rejects becomes a `PARSE001` error and parsing resumes after its semicolon (or right away when the failed parse already consumed it). For SQLite, a rejected statement first gets a second reading from a rescue grammar (`relune-parser-sql` module `sqlite`) that accepts what sqlparser's `SQLiteDialect` does not — bare-word, boolean, and signed `PRAGMA` values, `CREATE TRIGGER IF NOT EXISTS`, `NOT GLOB` / `NOT MATCH` / `ISNULL`, and multi-word type names such as `UNSIGNED BIG INT` — and otherwise delegates to `SQLiteDialect`; a unit test reads the `SQLiteDialect` source of the resolved sqlparser package and fails when it overrides a method the rescue does not delegate, so a sqlparser bump cannot silently drop one. For PostgreSQL, a rejected statement is matched against what `pg_dump` writes (module `pg_dump`): forms whose extra wording the schema does not depend on are rewritten and read again (`CREATE MATERIALIZED VIEW ... WITH [NO] DATA`, `CREATE INDEX ... ON ONLY`, `AS IDENTITY (SEQUENCE NAME ...)`), and statements about objects or settings the schema does not model (procedures, aggregates, casts, operators, statistics, publications, event triggers, `OWNER TO`, storage options such as `SET COMPRESSION` or `CLUSTER ON`, `SECURITY LABEL`, and psql meta-commands such as `\restrict`, which end at their line) become `PARSE002` warnings. That list is an allowlist that leaves out anything able to reach a modeled object (`CREATE SCHEMA`, which can embed tables; `DROP ... CASCADE`; an `ALTER` listing several actions), so a broken statement on a modeled object stays a `PARSE001` error. A statement the stock grammar reads only in part, stopping before an unknown trailing clause, also gets the second reading. Rescues only see statements the stock grammar rejected, so they never change how an accepted statement is read; migration parsing uses the same fallback.

---

## 7. Output adapters

| Output | Producer |
|--------|----------|
| Shared palettes / theme DTOs | `relune-render-theme` |
| SVG | `relune-render-svg` |
| Self-contained HTML | `relune-render-html` |
| Markdown documentation | `relune-app` (doc use-case, schema → Markdown) |
| `schema-json` / `graph-json` / `layout-json` | Core + layout serialization |
| Mermaid `erDiagram`, D2, Graphviz DOT | `relune-layout` (text from the same positioned graph) |

---

## 8. Configuration

CLI merges **defaults → TOML file → flags** for command settings (`render`, `inspect`, `doc`, `export`, `lint`, `diff`). Implementation: `crates/relune-cli/src/config.rs`. Required inputs still come from the CLI. Named `[viewpoints.<name>]` presets provide reusable focus/filter/grouping bundles for `render` and `export`, and are applied between command defaults and explicit CLI flags. After merge, render/export apply semantic validation for focus depth and filter combinations, and diff file inputs are classified by content instead of extension alone.

---

## 9. Diagnostics

Diagnostics are a first-class stream: parse errors, recoverable warnings, unsupported DDL, layout notices, and lint findings. Each carries a **stable code** and severity suitable for CI (`--fail-on-warning`, `--deny`). Partial success (warnings + output) is preferred over hard failure for exploratory use.

`LintIssue` separates **stable identifiers** (`table_id` — matches `Table::stable_id`) from **display names** (`table_name` — human-readable, schema-qualified), and now also carries a **review category** so CLI / JSON output can group issues into structure, relationships, naming, and documentation review lanes. Renderers and overlay builders use `table_id` to map issues to diagram nodes without ambiguity in multi-schema environments; CLI and text output use `table_name` for readability. `relune-app::LintResult` additionally includes a `review` summary that records the applied profile, active rule catalog, and suppressed issues after table exceptions.

Migration risk review (`relune review`) reuses the same diagnostic stream and adds `RiskFinding` with `rule_id` (`risk/<kebab>`), `severity` (`breaking` / `caution` / `warning` / `info`), and stable target identifiers (`table_id`, `column_name`, `fk_name`, plus `constraint_name` and the key's `columns` when a finding concerns an index, constraint, or foreign key). `ReviewRuleId::metadata()` / `ReviewRuleId::all_metadata()` expose a serializable `ReviewRuleMetadata { rule_id, default_severity, description }` snapshot — the single source of truth for `relune review --list-rules`, the WASM bindings (returned alongside each response as `applied_rule_details`), and any downstream rule-legend UI. Per-rule severity overrides from `[review.severity_overrides."<rule-id>"]` are applied as a post-processing step after rule evaluation and before summary aggregation, so `summary` counts and the `--deny` decision both reflect overridden severities.

Rules share one `RuleContext` built per run: tables of both sides indexed by `stable_id`, the FKs of `before` grouped by the table they reference (resolved once with `resolve_table_reference`), and the FKs the diff removes. Referenced-object checks (`risk/drop-*-referenced`, the severity of `risk/drop-pk-or-unique`) read that index instead of rescanning every table per change, and count self-referencing FKs like any other.

Lock-risk rules are dialect-scoped: `run_rules` reads `EffectiveDialect` and skips a rule whenever its `dialect_scope` does not include the resolved dialect. `risk/add-index-on-large-table`, `risk/add-fk-on-existing`, and `risk/alter-column-type` activate for `Postgres` or `Mysql`; `risk/rewrite-table` is MySQL-only because the rule encodes MySQL's full-table-rebuild semantics (PostgreSQL handles the same edits without a rewrite). The `default` profile stays silent in skip cases, but when a caller pins a lock-risk rule via `--rules` / `[review.rules]` and the dialect does not match (including `Auto`, `Sqlite`, or a `Postgres`-vs-`risk/rewrite-table` mismatch), the skip surfaces as a single info-level diagnostic (`REVIEW001`) so the response explains why no findings were produced.

When the caller leaves `--dialect` at its default `auto`, the review use case promotes it to a concrete `EffectiveDialect` whenever the SQL parser resolved both the before and after inputs to the same dialect (e.g. both look like Postgres → `Postgres`). DB-URL inputs use the URL scheme as the parser-side signal; schema-JSON inputs carry no parser dialect and stay `Auto`. If the two sides resolve to different dialects, `EffectiveDialect` stays `Auto` and a single warning diagnostic (`REVIEW002`) is emitted so the user can tell that lock-risk evaluation was skipped because of the mismatch rather than silently. The originally requested dialect and the resolved effective dialect are surfaced in `relune-app::ReviewResult` (`requested_dialect` / `effective_dialect`), in the WASM response, and inline in the CLI text/markdown reports.

**Migration SQL.** `ReviewRequest.migrations` carries the ordered migration files. `relune-parser-sql::parse_migration` splits them on top-level semicolons from the token stream, so every statement keeps its file and line even when the grammar cannot read it, assigns transaction blocks from `BEGIN` / `COMMIT` (or one per file under `TransactionMode::PerFile`), and turns each statement into `relune-core::migration::MigrationOperation`s (index builds with `CONCURRENTLY`, constraints with `NOT VALID`, `VALIDATE CONSTRAINT`, `SET NOT NULL`, renames, `UPDATE`, ...). Forms the grammar misreads (`DROP INDEX CONCURRENTLY`, `REINDEX`) are classified from their keywords, and unreadable statements stay `Unanalyzed` with a `REVIEW003` warning. The schemas still decide what changed: `MigrationScript::apply_renames` rewrites `before` (tables, columns, and the foreign keys and indexes that name them) so renames compare as the same object, and after the rules run, `review::assess_migration` attaches each finding's `sources`, judges on PostgreSQL whether the statements avoid the finding's risk (`ExecutionNote` with a `mitigated` / `confirmed` / `unverified` verdict; mitigated findings drop to `info` and severity overrides no longer apply to them), and adds the rules that only statement order shows (`risk/rename-*`, `risk/concurrently-in-transaction`, `risk/set-not-null-scan`, `risk/constraint-not-validated`). An `UPDATE` is never taken as proof of a complete backfill. `ReviewResult.migration` records the files, statement count, transaction mode, and unanalyzed statements.

Rules can only evaluate what the parser modeled, so `relune-app::ReviewResult.inputs` records per-side parse coverage: whether the input produced no tables, views, or enums (`empty`), and how many `PARSE002` unsupported constructs were skipped (`unsupported_constructs`). The text/markdown formatters print a "coverage is incomplete" warning whenever either side is not fully covered, and the WASM response carries the same `inputs` payload for the playground, so a clean review over a partially parsed migration is never presented as risk-free.

---

## 10. Layout

`relune-layout` owns graph layout, overlay annotations, and text diagram exports (Mermaid, D2, DOT). It provides hierarchical and force-directed node placement plus orthogonal backbones for routed edges; renderers can display those routes as orthogonal or curved paths, while `straight` edges are emitted as direct source-to-target segments. Force-directed mode still uses rank-guided hierarchical seeding to keep requested flow directions stable, then mirrors/swaps the final placement for reversed or horizontal directions without changing the user-facing spacing semantics. Separating it from `relune-core` keeps a clear boundary between the semantic graph and geometry, and allows targeted benchmarks.

Phases: build layout graph → grouping/focus → **card density** → layout algorithm → coordinates → **auto-tune spacing** → **global port assignment** → **obstacle-aware channel selection** → **parallel edge bundling** → **self-loop detour handling** → **label collision avoidance** → bounds. Handles cycles, join tables, views, enum references, and multi-schema namespacing. Collapsing join tables only hides binary join tables whose sole edges are two foreign keys to distinct tables; a candidate referenced by other tables or views, or carrying extra foreign keys, stays visible so no relationship disappears.

**Card density** — `LayoutSpec::density` (`overview` / `keys` / `full`) decides which columns each card lists before any card is sized. `overview` cards are a header alone; `keys` cards keep primary and foreign key columns plus every column an edge names at that end, and end with a `+N columns` row for the rest, even on a card that lists none (a view without keys), so it never reads as an overview card; `full` lists every column. `PositionedNode::omitted` records how many columns a card leaves out, how many of them are primary keys (so tooltips still count keys on overview cards), and whether the card draws the counting row. The unlisted columns are dropped from a copy of the layout graph, so node sizes, port rows, and routing all see exactly the rows that are drawn, and the HTML metadata still carries every column from the original graph. An unset density means `full`, falling back to `overview` once the node count passes `compaction.threshold × compaction.hide_columns_threshold_multiplier`; `LayoutConfig::density_fallback_notice` gives the info diagnostic (`LAYOUT001`) that render, diff, and layout-json export report when that happens. The density is a generation-time choice: the viewer never re-lays out on zoom, and it has no per-table collapse, since hiding rows without re-routing would leave lines ending at rows that are no longer drawn.

**Placement model** — Ranks come from longest-path layering after breaking foreign-key cycles with a greedy (Eades–Lin–Smyth) feedback arc set, so a dense cycle spans only the layers its acyclic skeleton needs. Crossing reduction runs on a proper layered graph: edges spanning several ranks are split into virtual nodes (shorter edges first, within a budget proportional to the node count), nodes without neighbours in the adjacent layer keep their slot, and the sweep keeps the ordering with the fewest crossings seen. Within each lane, alternating down/up sweeps move every ranked row toward the median centre of each node's neighbours (a weighted isotonic regression per row, bounded by the widest row), so parents and children line up without reordering or widening the lane. Nodes are then split into clusters: weakly connected components, merged with their group so a group container never spans two clusters. Inside a cluster, groups sit side by side as lanes that share the cluster's rank rows, so edges between groups still flow along the primary axis, and tables without any edge are packed into a grid below their lane. Clusters are wrapped into shelves along the secondary axis, sized toward a screen-friendly aspect ratio but never narrower than the widest cluster, so a single connected schema keeps its original placement. Routing uses the packed row index as the rank, and rows are disjoint bands along the primary axis. In force-directed mode, the packing pass only separates items that share a rank row, are directly linked, or sit next to a self-loop, so unrelated tables on different ranks can share a column; routing rows are then recomputed as disjoint bands of the final primary-axis extents. Each node's summed edge attraction is capped so the damped simulation stays stable around hubs referenced by hundreds of tables. Force-directed repulsion and overlap resolution use a uniform grid sized from the median node, with each node registered in every cell it covers, so one oversized table does not degrade them to O(n²); overlaps left after the pass budget are removed by a deterministic sweep.

**Routing model** — Layout returns one canonical orthogonal backbone for routed edges. Hierarchical routing uses `port -> stub -> channel -> stub -> port`, then scores inter-rank, same-rank, and reverse-flow channel candidates in a deterministic greedy edge order. Foreign keys point from a child to the parent ranked above it, so that direction is the regular inter-rank flow whose channels must stay inside the gap between ranks; only edges pointing down the ranks are reverse edges. Bypass lanes start outside every node overlapping the rectangle spanned by the endpoints, and their stubs step out of each rank on the side facing the other one, judged by where the ranks sit so bottom-to-top and right-to-left layouts bypass cards too. Groups are positioned before routing, and each group heading's text area joins the cards as an obstacle for channels, detours, and labels, so no line runs through a heading. Obstacle checks look nodes, headings, and placed labels up through a uniform-grid spatial index around each route segment instead of scanning every node per candidate. Candidate scoring treats obstacle hits, endpoint-side violations, and primary-direction backtracking against rank order as hard constraints; next it ranks candidates that keep a 30px straight run at each card before the first bend (`MIN_ENDPOINT_STUB`, room for a whole Crow's Foot marker), adding lanes every 10px across the part of the rank gap that allows it, and only then weighs soft costs for clearance, route length, bend count, center deviation, and channel congestion, which counts edges on any channel within 9px so parallel lines never run side by side as one. Ranks sit 104px apart by default (also the compaction floor), enough for a marker at each end of a line and a label between them. After route selection, nearby parallel edges on the same channel may share a bundled trunk for readability; bundle anchors also reach past the marker. A vertical route whose ends are under 16px apart is drawn straight when one end can slide along its top or bottom side without crowding another port or crossing a card; side ports stay put, since their height names a column row. `orthogonal` and `curved` reuse this backbone, while `straight` skips control points and renders as a direct source-to-target segment.

**Quality passes** — After backbone routing, labels are placed on their own line: cards, headings, endpoint markers, and other labels are hard obstacles, while other lines and the label's own bends are soft ones, so a label takes the clearest spot along its line, steps aside only as far as still touches the line (measured across the local segment), and moves farther out (`nudge_label`) only when every spot on the line covers something hard. The relaxation passes that settle labels against each other score every candidate spot through one grid index of all cards, headings, markers, line samples, and labels (`label_obstacles`), so a spot only visits the obstacles around it however long its line runs. In each pass a label already clear on its line stays put, and any other label searches again from its exact projection onto its line, so the spot it holds is the first candidate and wins ties; a label moves in a later pass only when its surroundings changed, and the passes (at most three) stop early once a pass moves no label. `detour_around_obstacles` is no longer part of the non-self-loop path and is only used for self-loop handling, while routing keeps a detour activation count for any non-self-loop edge whose final backbone still intersects padded obstacles. Additionally, `auto_tuned` adjusts horizontal/vertical spacing based on node count and edge density before coordinate assignment, and port slot offsets keep parallel edges stable on each node side, 24px apart and no closer than 20px so neighbouring Crow's Feet never merge, shrinking further only when the side itself is too short. Ports that tie on where the other card sits break the tie by column row only on left and right sides, so lines between the same two cards never cross. Self-loops are assigned after every other edge: each leaves at its foreign key row and re-enters at the referenced row (or spans at least 22px around the middle of a card without rows), takes the left or right side with fewer ports, and is packed with the other ports there. `layout-json` exposes this routing state through graph-level and per-edge `routing_debug` metadata so fixture diffs can explain side policy, slot assignment, and selected channel coordinates directly. Finally, the canvas is fitted to every drawn element (nodes, groups, routes with marker room, and labels with a 16px margin, including group labels that extend past their container); when routing places content left of or above the origin, the whole drawing is shifted so the `0 0 width height` viewport never clips it.

Fixture-level routing regressions are audited in
`crates/relune-app/tests/fixture_render_audit.rs`, which snapshots `layout-json`
routing patterns across the main SQL fixtures and checks that the rendered SVG
and the HTML viewer metadata carry exactly the laid-out nodes and edges. A property test lays out
generated schemas (self references, cycles, parallel foreign keys, schemas and
prefixes) in every direction, algorithm, edge style, and grouping, and requires
finite coordinates, non-overlapping nodes, edge endpoints on node borders
(self-loops aside), content inside the canvas, and identical output across runs. `crates/relune-layout/tests/large_schemas.rs`
checks finite coordinates, non-overlapping nodes, and canvas containment on
generated 500–2000 table schemas in release mode (`make test-large`, a separate
CI job), and `make bench` times those layouts along with validation, lint, diff,
and review rules on generated 2000–10000 table schemas
(`crates/relune-core/benches/schema_scale.rs`).

**Overlay** (`overlay` module) — A `DiagramOverlay` attaches diff state and risk annotations to nodes and edges by stable ID, without modifying the positioned graph itself. What changed and how risky it is are separate fields: a node's `change` (`NodeChange`: `ChangeKind`, summary, detail lines) and `column_changes` (`ColumnChange`: `ChangeKind` plus the previous type when the type changed), and an edge's `change` (keyed by source, target, and both column lists, so parallel relationships between two tables stay apart), record the change kind, while a node's `annotations` carry review findings ranked by `ReviewSeverity`. `build_diff_overlay` in `relune-app` fills the change fields from the `SchemaDiff` and the annotations from the same rule evaluation `review` uses (`DiffRequest::review` carries the `[review]` rule selection, suppressed tables, and severity overrides) for the dialect both inputs resolve to. When the render graph is built, `DiagramOverlay::apply_column_changes` copies each column's `ColumnChange` onto `LayoutColumn::change`, so card widths (`metrics::column_row_width`) make room for `before → after` and the `keys` density keeps every changed column listed. Renderers accept an optional overlay and apply visual cues when present. When no overlay is provided the diagram renders normally.

---

## 11. Rendering

- **Theme** (`relune-render-theme`) — Shared palettes and theme-facing DTOs consumed by both renderers. `ThemeColors` includes `selection_color`, the blue-grey used by both renderers for hovered, highlighted, and selected elements and by the viewer chrome, so it never shares a hue with kind marks or review severities; `badges` holds the PK / FK / IX badge colors that SVG cards and the viewer's detail drawer share; and `group_fill` / `group_stroke` give group surfaces and their occasional boundary.
- **SVG** (`relune-render-svg`) — Geometry, edge paths, labels, themes, embedded CSS. Tables, views, and enums share one positioned graph and are styled by node/edge kind. When a `DiagramOverlay` is provided (`diff` module), change kind and risk get separate visuals: a changed card is outlined in its change kind's color (`ThemeColors::diff`, dashed when removed) with a `+` / `−` / `~` marker in the header's text inset, a card added or removed as a whole is tinted throughout, and a changed row of a modified card gets a faint row tint and a marker in the inset, so marking needs no extra width; a changed type is drawn as `before → after` with the current type emphasized; changed relationship lines take the change color, a heavier stroke, and a dash when removed. Independently, a card with review findings gets a solid pill straddling its top border naming the highest severity and how many findings carry it (`breaking 1`, colors from `ThemeColors::risk`, whose magenta / orange / indigo / slate hues never repeat a change kind's green / red / amber, so a removed card's outline and its `breaking` label stay two signals). Tooltips list the change summary, its details, and every finding. Nodes, rows, and edges carry `diff-added` / `diff-removed` / `diff-modified` and `risk-<severity>` classes for downstream styling; unchanged cards keep their normal colors as context. Visual conventions: node cards use the theme's neutral surface, a 1px border, and a header divider, with the node kind shown only by a small colored mark before the table name; column rows draw the name left-aligned and the type right-aligned, with PK / FK badges, a `?` nullable marker, and the IX badge in fixed per-node slots (`relune_layout::metrics::ColumnSlots`) so they line up down the card; names and types share one clip per node; PK / FK / IX badges use per-theme colors that step down in weight (solid neutral PK, blue FK, grey IX), and the legend draws the same badges, plus the change markers and a sample risk label when an overlay marks changes, in a footer the canvas grows by below the graph bounds (`legend_footer_height`, shorter when a narrow canvas scales the bar down), so it never covers a card or line; groups are a faint `group_fill` surface with a small heading and no frame, band, or shadow, and get a thin solid boundary only when `ambiguous_groups` finds another group or a non-member card overlapping the surface; edge arrow uses an open-chevron marker with `userSpaceOnUse` for constant size; cardinality markers use enlarged viewBoxes for density resilience. FK lines are thin strokes in the theme's quiet `edge_stroke`, while enum and view lines are dashed in their kind mark's hue; hovering a line recolours it in `selection_color`, with no glow or animation. Line labels stay in static SVG so the file reads on its own; their pills are centered on the layout's label position and drawn in one layer above every line and card, so no line cuts through a label. The HTML viewer renders with `labels_on_top` off, keeping each label inside its edge group where hover and selection styles reach it. Text and attribute values go through the shared escaper, which also replaces characters XML 1.0 forbids (C0 controls other than tab/newline/CR, U+FFFE, U+FFFF) with U+FFFD so the file always parses.
- **HTML** (`relune-render-html`) — Wraps SVG with interactive behavior (pan/zoom, search, filters, grouping toggles, highlights) and embeds node/edge kind metadata for client-side features. Hover uses a lightweight popover plus subtle 1-hop preview, while click promotes a node into fixed selection and opens the detail drawer; highlighted tables are outlined in a per-theme blue-grey `--selection-color` rather than glowing, so selection never shares a hue with kind marks or warnings; neighbors that reference the focused table get a dashed outline and the tables it references a solid one, so direction reads without a second hue. Nodes are indexed once at load, and hover only touches the previewed neighborhood without rebuilding the object browser; clicking a line (each line is also a focusable button activated with Enter or Space), or a relationship in a table's drawer, selects that relationship: its path and ports, both endpoint tables, and every column on each end (all columns of a composite key) are emphasized, and a relation card in the drawer's place lists one `from.column → to.column` line per column pair. The card is a live region that takes focus when chosen from the keyboard, and closing it returns to the originating drawer. Each line gets a wide transparent hit path in the viewer only, so the thin stroke stays easy to click at any zoom, and focus that would scroll the clipped viewport is turned into a pan. Line labels are hidden in the viewer until a line is hovered, focused, highlighted, or selected. Lines share one roving Tab stop; arrow keys, Home, and End move between lines that a hidden group or filter has not removed, and focus on a line that gets hidden moves to the first visible one. The explorer sidebar leads with search and the object list, with Filters and Groups as collapsed `<details>` sections whose open state, like the sidebar's hidden state (`S`), persists in session storage; the detail drawer sizes to its content, the minimap steps left of and above an open drawer so it never sits under the zoom controls, the floating filter bar shows only while the sidebar is hidden and drops below the sidebar's open button on narrow screens, hiding the sidebar moves focus held inside it to that button, and hiding a group also hides its surface, label, and minimap rectangles. The drawer's key pills reuse the theme's badge colors. Search, the object browser, and URL restoration share one metadata matcher (names, schema, id, column names and types), so tooltip and badge text never match. Shareable URL hashes write list values (facets, hidden groups) as repeated parameters, record a selected relationship as `r=from(columns)>to(columns)` in place of the table selection (a duplicate foreign key on the same columns adds `~2`, `~3`, ... in metadata order), and restoring a hash on load or Back/Forward resets whatever it omits (search, facets, filter mode, hidden groups, selection) to the default view and only replaces the current history entry; keyboard shortcuts ignore Ctrl/Cmd/Alt chords. When a `DiagramOverlay` is provided, each table's metadata (JSON) carries `diff_kind` and `diff_details`, each column `diff_kind` and `previous_data_type`, each edge `diff_kind`, and each table's review findings go into `issues` with their review severity. The detail drawer shows the change kind badge, a Changes list (including FK, index, and check changes), `before → after` types, and a Risks section listing each finding with its severity and mitigation; the hover popover and object browser show the same `breaking 1`-style risk label as the SVG, and the filter panel offers Changes and Risk facets. `relune review --format html` reuses that diff document and embeds a `ReviewReport` (`relune-render-html::review`) in a second JSON script: the findings most severe first with each rule's description, the input coverage and dialect notes, and for every table a finding names a line diff of its definition before and after (`relune-app` writes each table as SQL-like lines without separators, so adding a column changes no neighbouring line, and records which lines each finding is about from its columns and constraint names). The `review_panel` viewer module lists the findings in the sidebar and, through `selection.focus(nodeId, columns)`, selects the finding's table, marks its columns with the same row bands as a selected relationship, and centers it. Viewer logic is TypeScript under `crates/relune-render-html/ts/`; bundled JS is committed under `crates/relune-render-html/src/js/` and consumed via `include_str!`. The pure state/action helpers (`*_state.ts`, `*_actions.ts`, edge dimming, viewer runtime) have unit tests, and the search, highlight, pan/zoom, and URL-state modules are exercised against viewer markup; all are Vitest suites (`ts/*.test.ts`, happy-dom) run through `make test-html-viewer`. Node + pnpm are required for renderer development when regenerating those bundles, but Rust builds consume the committed assets without installing frontend dependencies at build time.

The two crates are separate to keep low-level vector output apart from document bundling and JS tooling.

---

## 12. WASM boundary

- Export a **small, stable** API surface (prefer request/response JSON or a few entrypoints).
- No DB networking or filesystem in the WASM graph path.
- Deserialize into the same DTOs `relune-app` uses on native.
- The public GitHub Pages schema workbench is a thin static client over `relune-wasm`; it must not fork rendering, inspect, export, lint, diff, or review logic from the CLI path.
- The playground bundle is built with the size-oriented `wasm-release` Cargo profile (`opt-level = "s"`, fat LTO, one codegen unit) and post-processed by `wasm-opt -Os`; `make build-playground` fails when the optimized binary exceeds 4 MiB so size regressions surface in CI.
- The workbench keeps DOM wiring in `playground/src/main.ts` and its pure URL/localStorage state handling and display formatting in `state.ts` / `format.ts`, which are covered by Vitest suites run through `make test-playground` (before the WASM smoke build).
- Review entrypoints are `review_from_sql` and `review_from_schema_json` (mirroring `diff_from_sql` / `diff_from_schema_json`). Both accept a `WasmReviewRequest` (deserialized as camelCase from JS) with `beforeSql` / `beforeSchemaJson` / `afterSql` / `afterSchemaJson`, plus `format` (`text` / `markdown` / `json`), `rules` / `exceptRules` / `exceptTables`, `deny`, `severityOverrides`, and an optional `dialect`. The response shape is `{ review, diagnostics, denied, content?, applied_rule_details }`: `review` matches `relune-core::ReviewResult` for type-safe consumers, `content` mirrors the CLI’s `--format <fmt>` string output (the `json` form matches `relune review --format json` byte-for-byte so the playground’s download is the same artifact as the CLI, and `html` is the same review report), and `applied_rule_details` carries `ReviewRuleMetadata` for rule-legend rendering.

---

## 13. CLI

`relune-cli` should stay **thin**: argument parsing, config load, reading inputs, calling `relune-app`, writing outputs, mapping errors to exit codes. Parsing, layout, and rendering belong in other crates. `--dialect` (and the equivalent TOML `[review.dialect]`) is consumed in two places: the SQL parser uses it to disambiguate dialect-specific syntax, and `relune review` forwards it as `EffectiveDialect` so dialect-scoped rule evaluation activates without a separate flag.

The composite GitHub Action under `action/` is a thin shell over the same `relune-cli` binary — it carries **no review or domain pipeline logic** in YAML or shell. `mode: review` shells `relune review --emit-summary <PATH>` once (`action/review.sh`): the same invocation writes the user-visible report at `output-path` and a structured JSON summary to a runner-temp path, so `has-findings` / `summary-*` can be derived from the summary file independently of the `--deny` exit code while `has-blocking-findings` follows the rc directly. This single-pass behavior is purely CI-side orchestration; surface boundaries (CLI, WASM, action) translate requests, while the review pipeline itself stays in `relune-app` / `relune-core`.

---

## 14. Security notes

- **SQL DDL mode** — Parsing only; never executes SQL.
- **Introspection** — Read-only metadata queries. The connection URL is **fully trusted**: Relune connects to exactly the host it names and performs no allow/deny-listing of destinations (no SSRF guard against link-local, private, or cloud-metadata addresses), so never hand it an untrusted DSN. Required privileges: PostgreSQL needs read access to the system catalogs (`pg_catalog` / `information_schema`); MySQL/MariaDB needs `SELECT` on `information_schema` plus the `SHOW VIEW` privilege to populate view definitions (without it `VIEW_DEFINITION` comes back empty, which is normalized to "no definition" and logged); SQLite needs read access to the database file. MySQL/MariaDB introspection is scoped to the database selected by the URL (`DATABASE()`); a URL without one is rejected. Servers that cannot set a session statement timeout fall back to the overall introspection deadline.
- **HTML** — Self-contained output; escape untrusted names in SVG/HTML layers (maintain parity when adding fields).

---

## 15. Product evolution

```text
ERD generator → schema explorer → diff/lint in CI → editor integrations
```

The explicit intermediate models and crate boundaries exist to support this path without rewriting the core.

---

## 16. Checklist for new work

- Does it keep **core logic target-agnostic**?
- Is it **deterministically testable** (fixtures, snapshots)?
- Are **public types** Relune-owned, not leaked third-party internals?
- If it cannot run on WASM, is it **isolated** (e.g. behind `relune-introspect` / CLI only)?
- Does **business logic** land in `relune-core` / `relune-layout` rather than the CLI?
- Does it help users **understand large schemas** (focus, grouping, stable exports), not only “more pixels”?
