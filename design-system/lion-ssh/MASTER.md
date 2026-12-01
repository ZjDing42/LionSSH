# Lion SSH Design System — Direction A (Graphite Dark + Editorial Mineral Light)

## 1. Visual Direction
Lion SSH follows a restrained desktop-tool aesthetic inspired by Linear and Raycast — zero blue-tinted dark slates, zero background glows, zero gradient buttons, zero colored icon boxes, and zero box-in-box nesting:

- **Dark Mode (Neutral Graphite)**: Pure neutral charcoal canvas (`#0e0e10`), rail (`#111113`), surface (`#161619`), and hairline rules (`#252529`), paired with high-contrast monochrome CTAs (`#f4f4f5` / `#09090b`) and calm telemetry accents.
- **Light Mode (Warm Alabaster + Mineral Accents)**: Warm paper-stone canvas (`#f4f4f2`) and distinct rail (`#ededeb`) with crisp white cards (`#ffffff`), accented by **Mineral Cobalt (`#2f5bea`)**, **Iris Violet (`#7c5cfa`)**, and **Emerald (`#15803d`)** so the daylight UI feels crisp, lively, and well-proportioned without looking washed out or gray-only.

---

## 2. Design Tokens

### Typography
- **UI & KPI Numbers (`--font-sans`)**: `'Segoe UI Variable Text', 'Segoe UI', -apple-system, BlinkMacSystemFont, 'PingFang SC', 'Microsoft YaHei UI', 'Microsoft YaHei', sans-serif` with `font-variant-numeric: tabular-nums` for counters and KPI figures.
- **Technical Mono (`--font-mono`)**: `'Cascadia Mono', 'Cascadia Code', 'JetBrains Mono', 'Fira Code', Consolas, 'SFMono-Regular', Menlo, monospace` — used strictly for hosts, paths, Job IDs, ports, timestamps, SSH fingerprints, and terminal/editor surfaces.

### Geometry & Anti-AI Rules
- Tight radii: `--radius-xs: 4px`, `--radius-sm: 6px`, `--radius-md: 8px`, `--radius-lg: 9px`.
- Plain inline section icons (no 28px colored square backgrounds).
- Clean solid-border sidebar actions (no dashed borders).
- Horizontal 3-column storage strip separated by 1px vertical rules (no nested cards or full-tile color washes).
- Idle GPU tiles keep neutral surfaces with a crisp `2.5px` left emerald indicator (`--green`) rather than green background flooding.

---

## 3. UI & Smoke-Test Invariants
1. `.tools-card` immediately follows `.tunnel-card`; tool tiles keep order `['tool-codex', 'tool-terminal', 'tool-files']`.
2. `.gpu-meter` has zero internal padding and `.gpu-meter > span` has no `min-width`; Utilization (`--meter-util`) and Memory (`--meter-mem`) keep distinct computed colors.
3. `.gpu-progress-center` keeps `background-color: transparent`.
4. `.slurm-table` preserves `--slurm-table-min-width: 1220px`, all 11 `.slurm-col-*` width rules, and opaque sticky surfaces (`--slurm-sticky-surface`, `--accent-soft`).
5. `.modal.slurm-log-modal` spans `width: 100%` within `.slurm-log-backdrop { padding-inline: clamp(16px, 3vw, 64px); }` and `.slurm-log-text` preserves `white-space: pre`.
6. `.workspace` preserves `padding-left: 44px; padding-right: 44px;` across breakpoints, `.sidebar-section-title` avoids `text-transform: uppercase`, and document `scrollWidth <= innerWidth` across `800px`–`2560px`.
