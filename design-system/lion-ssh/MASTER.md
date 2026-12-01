# Lion SSH Design System — Clash Verge Desktop Style

## 1. Visual Direction
Inspired directly by **Clash Verge Rev**'s mature Tauri desktop aesthetic:
- **Light Mode**: Crisp light-white sidebar (`#fafbfd`), soft cool-gray canvas (`#eff1f5`), borderless pure-white elevated cards (`#ffffff`) with gentle ambient lift, ice-blue active navigation blocks (`#d6e7fa`), and vivid Verge Blue (`#1e88e5` / `#1976d2`) interactive controls.
- **Dark Mode**: Restrained matte charcoal canvas (`#1b1d24`), balanced dark-slate sidebar (`#262832`) and cards (`#252731`), deep-blue active navigation blocks (`#224e85`), and crisp unified Verge Blue + Warm Orange telemetry accents.

---

## 2. Core Principles
- **Surface Hierarchy via Contrast, Not Heavy Borders**: Floating cards rely on canvas-to-surface tone separation and subtle elevation rather than harsh 1px grids.
- **Unified Action Language**: Solid Verge Blue (`#1e88e5`) for primary buttons, active tabs/scopes, and switches; crisp blue-outlined buttons (`--outline-btn-border`) for card-header secondary actions.
- **Borderless Soft-Tinted Section Icons**: `32px` rounded-8 tinted badges (warm orange for GPU telemetry, soft blue for Storage/Slurm/Tunnels/Tools, neutral gray for Events) with crisp `15px` headings.
- **Plump `6px` Dual-Color GPU Meters**: Verge Blue (`#1e88e5` / `#2196f3`) for GPU Utilization and Warm Orange (`#ea7c1f` / `#f59e42`) for VRAM usage. Idle GPUs stay clean neutral without flooding the entire card green.

---

## 3. UI & Smoke-Test Invariants
1. `.tools-card` immediately follows `.tunnel-card`; tool tiles keep order `['tool-codex', 'tool-terminal', 'tool-files']`.
2. `.gpu-meter` has zero internal padding and `.gpu-meter > span` has no `min-width`; Utilization (`--meter-util`) and Memory (`--meter-mem`) keep distinct computed colors.
3. `.gpu-progress-center` keeps `background-color: transparent`.
4. `.slurm-table` preserves `--slurm-table-min-width: 1220px`, all 11 `.slurm-col-*` width rules, and opaque sticky surfaces (`--slurm-sticky-surface`, `--accent-soft`).
5. `.modal.slurm-log-modal` spans `width: 100%` within `.slurm-log-backdrop { padding-inline: clamp(16px, 3vw, 64px); }` and `.slurm-log-text` preserves `white-space: pre`.
6. `.workspace` preserves `padding-left: 44px; padding-right: 44px;` across breakpoints, `.sidebar-section-title` avoids `text-transform: uppercase`, and document `scrollWidth <= innerWidth` across `800px`–`2560px`.
