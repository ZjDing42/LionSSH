# Lion SSH Design System — Clash Verge Desktop Style

## 1. Visual Direction
Inspired directly by **Clash Verge Rev**'s mature Tauri desktop aesthetic:
- **Light Mode**: Soft off-white sidebar (`#eff2f6`), muted cool-gray canvas (`#e8edf3`), low-glare mist-white cards (`#f5f7fa`) with subtle ambient lift, dusty-sky active navigation blocks (`#dbe6f3`), and calm Slate Blue (`#4277b0` / `#3a71aa`) interactive controls.
- **Dark Mode**: Low-contrast matte charcoal canvas (`#22252d`), gentle slate-gray sidebar (`#282c35`) and cards (`#2a2e38`) with soft off-white text (`#cfd6e0`), dusty-navy active navigation blocks (`#2f4763`), and muted Blue + Warm Amber telemetry accents.

---

## 2. Core Principles
- **Surface Hierarchy via Contrast, Not Heavy Borders**: Floating cards rely on canvas-to-surface tone separation and subtle elevation rather than harsh 1px grids.
- **Unified Action Language**: Calm Slate Blue (`#4277b0` light / `#3e74ae` dark) for primary buttons, active tabs/scopes, and switches; soft blue-outlined buttons (`--outline-btn-border`) for card-header secondary actions.
- **Borderless Soft-Tinted Section Icons**: `32px` rounded-8 tinted badges (warm amber for GPU telemetry, soft blue for Storage/Slurm/Tunnels/Tools, neutral gray for Events) with crisp `15px` headings.
- **Plump `6px` Dual-Color GPU Meters**: Muted Steel Blue (`#4d86c2` / `#5592cf`) for GPU Utilization and Soft Amber (`#c78846` / `#cc8e4d`) for VRAM usage. Idle GPUs stay clean neutral without flooding the entire card green.

---

## 3. UI & Smoke-Test Invariants
1. `.tools-card` immediately follows `.tunnel-card`; tool tiles keep order `['tool-codex', 'tool-terminal', 'tool-files']`.
2. `.gpu-meter` has zero internal padding and `.gpu-meter > span` has no `min-width`; Utilization (`--meter-util`) and Memory (`--meter-mem`) keep distinct computed colors.
3. `.gpu-progress-center` keeps `background-color: transparent`.
4. `.slurm-table` preserves `--slurm-table-min-width: 1220px`, all 11 `.slurm-col-*` width rules, and opaque sticky surfaces (`--slurm-sticky-surface`, `--accent-soft`).
5. `.modal.slurm-log-modal` spans `width: 100%` within `.slurm-log-backdrop { padding-inline: clamp(16px, 3vw, 64px); }` and `.slurm-log-text` preserves `white-space: pre`.
6. `.workspace` preserves `padding-left: 44px; padding-right: 44px;` across breakpoints, `.sidebar-section-title` avoids `text-transform: uppercase`, and document `scrollWidth <= innerWidth` across `800px`–`2560px`.
