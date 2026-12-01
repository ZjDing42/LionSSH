# Lion SSH Design System — Obsidian & Porcelain Precision Console

## 1. Visual Direction
Lion SSH is a desktop infrastructure workbench combining SSH device management, NVIDIA GPU telemetry, Slurm job queues, port tunnels, remote file management, and multi-session terminals.

The redesigned UI follows the **Obsidian & Porcelain Precision Console** visual language:
- **Light Mode (Studio Porcelain)**: Crisp neutral alabaster canvas (`#f4f5f7`), elevated pure-white surfaces (`#ffffff`), cool slate borders (`#dfe4ee`), and deep ink typography (`#0f172a`).
- **Dark Mode (Obsidian Carbon)**: Low-glare deep obsidian canvas (`#0b0e14`), structured slate-carbon panels (`#141923` / `#1a2130`), subtle hairline borders (`#252f42`), and crisp off-white typography (`#f1f5f9`).
- **Primary Brand Accent**: Cobalt Blue (`#2563eb` light / `#60a5fa` dark), paired with semantic telemetry accents (Emerald `#059669` / `#34d399`, Violet `#7c3aed` / `#a78bfa`, Amber `#b45309` / `#fbbf24`, Crimson `#dc2626` / `#f87171`).

---

## 2. Design Tokens

### Typography
- **UI Sans (`--font-sans`)**: `'Segoe UI Variable Text', 'Segoe UI', -apple-system, BlinkMacSystemFont, 'PingFang SC', 'Microsoft YaHei UI', 'Microsoft YaHei', sans-serif` (zero external network fonts; CSP-compliant).
- **Technical Mono (`--font-mono`)**: `'Cascadia Mono', 'Cascadia Code', 'JetBrains Mono', 'Fira Code', Consolas, 'SFMono-Regular', Menlo, monospace` — used for hosts, ports, SSH fingerprints, GPU IDs/metrics, Slurm job IDs/elapsed/priorities, file paths, timestamps, and terminal/editor surfaces.
- **Numeric Rhythm**: `font-variant-numeric: tabular-nums` on all counters, metrics, countdowns, and table figures.

### Radius & Elevation
- `--radius-xs: 5px` (badges, mini pills, code tags)
- `--radius-sm: 8px` (buttons, inputs, tabs, callouts)
- `--radius-md: 11px` (nested stat tiles, GPU detail cards, tool entries, jump-host cards)
- `--radius-lg: 14px` (primary cards, modals, workspace containers)

### Contrast & Accessibility
- Normal body and secondary text maintains ≥ 4.5:1 contrast against its surface in both Light and Dark themes.
- Sticky table columns (`.slurm-table :is(tbody, tfoot) :is(td:first-child, td:last-child)`) and sticky headers use opaque background tokens (`--slurm-sticky-surface`, `--surface-soft`, `--accent-soft`) so horizontally scrolled content never bleeds through.
- Focus rings (`:focus-visible`) remain visible across every interactive control, and `prefers-reduced-motion: reduce` disables transitions, spins, and xterm cursor blink.

---

## 3. UI & Smoke-Test Invariants
1. **Card & Tool Order**: `.tools-card` immediately follows `.tunnel-card`; tool tiles keep the order `['tool-codex', 'tool-terminal', 'tool-files']`.
2. **GPU Meters**: `.gpu-meter` has zero internal padding and `.gpu-meter > span` has no `min-width`, preserving exact proportional fill width (`fillWidth === width * percent / 100`). Utilization (`--meter-util`) and Memory (`--meter-mem`) keep distinct computed colors.
3. **GPU Progress Ring**: `.gpu-progress-center` keeps `background-color: transparent` (`rgba(0, 0, 0, 0)`).
4. **Slurm Table Geometry**: `--slurm-table-min-width: 1220px` and the 11 `.slurm-col-*` width rules preserve exact compact column widths (`[108, 80, 164, 100, 96, 120, 92, 116, 152, 80, 112]`) and fixed numeric column widths on wide viewports.
5. **Slurm Log Dialog**: `.modal.slurm-log-modal` spans `width: 100%` within `.slurm-log-backdrop { padding-inline: clamp(16px, 3vw, 64px); }` (`≥ 90%` viewport width) and `.slurm-log-text` preserves `white-space: pre`.
6. **Viewport Overflow**: Zero horizontal document overflow (`scrollWidth <= innerWidth`) across `800px`–`1920px`.
