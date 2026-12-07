<!--
SPDX-FileCopyrightText: 2026 Mohamed Hammad <Mohamed.Hammad@SpacecraftSoftware.org>
SPDX-License-Identifier: GPL-3.0-or-later
-->

# Fairing — TODO

Fine-grained tasks for the milestone in progress. `PLAN.md` holds the milestone items;
this file holds the steps behind them and is rewritten as milestones open. Ticked means
done and checked. `cargo xtask progress` reads this file for the `TODO` row.

## M7 — Shutdown actions

- [x] T-095 Per-action shutdown line: `fairing splash --stage shutdown --action <poweroff|reboot|halt|kexec|soft-reboot>` (refused on other stages, reported as `action`); the theme contract's optional `layouts.shutdown.messages`, falling back to `message`; artefact format version 2, version 1 refused; the module's `fairing-shutdown@<action>.service`, one per final target, replacing `fairing-shutdown.service`; draft requirements FRN-SRS-107 and FRN-SRS-108, FRN-SRS-035 and FRN-SRS-090 amended in draft, with unit, module-eval and VM tests; the initrd copy built with `opt-level = "s"` to keep its size budget in band
- [x] T-097 A diagnostic written after stderr has closed no longer crashes the splash: `eprintln!` panicked on `EPIPE` and the release profile aborted, so the shutdown splash dumped core at the final kill, when journald exits with it (reported on the T490s, 2026-10-26); stderr writes now drop a failed line, with a regression test
- [ ] T-096 FRN-SRS-107 and FRN-SRS-108 baselined, the FRN-SRS-035 and FRN-SRS-090 amendments confirmed, and a reboot and a power-off on the T490s seen to show "Restarting" and "Powering off"; the first-frame figure re-measured with the size-optimised initrd binary (maintainer). 2026-12-05: FRN-SRS-107 and FRN-SRS-108 baselined and both amendments confirmed; the T490s checks remain

## Branding refresh

- [x] T-098 Vendor the current square emblem and full Steelbore wordmark; fit both without distortion, use the wordmark in the reference boot/shutdown layouts, and verify palette colouring and memory-backend previews

## M6 — Greeter handoff

- [x] T-093 `--handoff-console <path>`: at the greetd handoff, before the display is released, stage 2 writes the theme's canvas and text colours into the console's palette entries 0 and 7, hides the cursor and clears it; a console that cannot be opened is a `HANDOFF_CONSOLE` warning, never a failed handoff; the NixOS module passes greetd's VT; draft requirement FRN-SRS-106 with tests (Gantry P-021)
- [x] T-099 No black console at switch-root: before the initrd splash stops there on DRM/KMS with `/sysroot` mounted, it readies the foreground console (`/dev/tty0`) with the theme's canvas and text colours, hides its cursor and clears it, then writes its last frame into the DRM driver's console framebuffer (`fairing_render::leave_frame`, `/dev/fb0` named `*drmfb` only); each failed step is a `SWITCH_ROOT_CONSOLE` warning; never under an agent or CI harness; draft requirement FRN-SRS-110 with tests (reported on the T490s, 2026-12-05)
- [x] T-101 An initrd emergency or rescue shell never starts over the held splash: a frame left on the console at switch-root is marked with `/run/fairing/held` (a failed mark is a `SWITCH_ROOT_CONSOLE` warning), and the module's initrd `fairing-console-reset.service`, conditioned on the mark, ordered after `fairing-initrd.service` and before `emergency.service` and `rescue.service`, resets the console's palette, shows its cursor and clears it; draft requirement FRN-SRS-112 with unit and module-eval tests (review of PR 19)
- [ ] T-100 FRN-SRS-110 baselined and verified by a recorded boot on the T490s: the logo stays up from the initrd splash to the stage-2 splash, with no black second (maintainer)
- [ ] T-094 FRN-SRS-106 baselined and verified by a recorded boot on the T490s with Gantry: no black console between the splash and the login screen (maintainer)

## M5 — Release 0.1

- [x] T-080 Budget register: the initrd binary ceiling as a draft requirement; `doc/budgets.toml` (ceilings, requirements, reference machine and workload) and `doc/measurements.toml` (dated figures); `cargo xtask budgets` computes margins and §22.3 bands, blocks a red or exceeded margin, and generates `doc/budgets.texi`; CI measures binary and artefact size on every build
- [x] T-081 Coverage: a `cargo-llvm-cov` CI job holding every product crate at 80 % line coverage or more, hardware-only modules excluded by an explicit list
- [x] T-082 Mutation testing: a scheduled `cargo-mutants` run on `fairing-askpass` and the splash lifecycle, every surviving mutant killed or justified in `doc/mutants.toml`
- [x] T-083 Release packaging: `cargo xtask dist` builds the source and vendored archives with `git archive` (packaging and manifest export-ignored, so their checksums break no cycle) and writes version and SHA-256 into `packaging/default.nix`, `packaging/guix.scm` and `packaging/PKGBUILD`; CI builds the PKGBUILD and the Guix package from the archive
- [x] T-084 SBOM and release manifest: CycloneDX from the locked inputs; `cargo xtask manifest` (identity, artifacts and checksums, provenance, verification summary, budgets, known issues, conformance); a release workflow on `v*` tags drafts the release with every asset
- [x] T-085 SECURITY.md support window, RELEASING.md (clean-environment installs from all three packages, the signed tag), CHANGELOG `[0.1.0]` ready to date; `make pdf` from the dev shell (P-055). Checked 2026-12-05: `make check`, `make info html` and `make pdf` pass in `nix develop`; the RELEASING.md Nix install ran from a dry-run `cargo xtask dist` archive of f689c54 (`fairing --version` 0.1.0); the CHANGELOG's stray entry is back under `[Unreleased]`
- [x] T-086 Manual (Releasing, Budgets chapter), README, AGENTS, SKILL, CHANGELOG
- [x] T-087 Adversarial review folded in
- [x] T-088 M5 pull request reviewed and merged
- [x] T-092 Measurement kit for T-089: the splash report times a lost output's return (`reacquire_ms`, with an `OUTPUT_BACK` line), a question's wait from its file's write (`ask_detect_ms`), the answering frame (`grab_release_ms`) and a journal entry's way to the shown overlay (`overlay_entry_ms`); `cargo xtask measure` collects them and the three VT figures, `--record` writes them; RELEASING.md has the procedure
- [ ] T-089 Time budgets measured on the T490s into `doc/measurements.toml` (maintainer, RELEASING.md "Measuring on the reference machine")
- [x] T-091 Decide which build the initrd-binary budget binds: CI's `cargo build --release --no-default-features` measures 1,954,776 B (25.4 %, green), but nixpkgs' build of `fairing-initrd`, the copy the module puts in the initrd, measured 2,335,792 B locally on 2026-10-16 (10.9 %, amber) (maintainer). Decided at G1: the shipped Nix build; CI's `nix` job measures `packages.fairing-initrd`
- [ ] T-090 v0.1.0: G1 and G3 passed, installs verified, signed tag pushed, release published (maintainer)

## M4 — Operator and accessibility

- [x] T-068 Event-driven failure detection (P-045, T-052): systemd's `JobRemoved` and `JobNew` signals and the `NFailedUnits` change end the splash within 1 s however slowly PID 1 answers property reads
- [x] T-069 Accessible mode resolved once: `--accessible`/`--no-accessible`, `SPACECRAFT_A11Y`, kernel `fairing.accessible=1`; off unless a trigger is present; reported with its source
- [x] T-070 Text backend: `Fairing <NN>% <status>` at most once a second, prompts as plain text, no ANSI sequences, on the console
- [x] T-071 Frame sequences played in a loop at the theme's rate; reduced motion (accessible mode, `--reduced-motion`, `fairing.reduced_motion=1`) draws the first frame only and moves the bar without easing
- [x] T-072 Journal overlay: Esc toggles the last 40 entries at notice or higher from `journalctl -o json --follow`; Up/Down, PgUp/PgDn and j/k scroll; keyboards read without a grab while no prompt is open
- [x] T-073 Shutdown splash: `fairing splash --stage shutdown` draws the shutdown layout until killed; `fairing-shutdown.service` from shutdown.target to the final kill
- [x] T-074 M3 follow-ups: the Caps Lock state read from the keyboard's LED when a grab starts; glyphs rasterised for an echoed answer dropped when its prompt closes
- [x] T-075 Module, module-eval and VM tests for the shutdown unit, the overlay's `journalctl` in the initrd and accessible mode
- [x] T-076 Manual (overlay, accessible mode, reduced motion, shutdown), README, AGENTS, SKILL, CHANGELOG
- [x] T-077 Adversarial review folded in
- [x] T-078 M4 pull request reviewed and merged
- [ ] T-079 Screen-reader run on the console with the text backend (Orca or espeakup, brltty), dated note in README.md (maintainer, P-044)

## M3 — Unlocks a LUKS root

- [x] T-053 `ask.*` parser in fairing-askpass: 64 KiB and UTF-8 checked before any field, fixed-capacity fields, `Id=`, `Message=`, `Socket=`, `NotAfter=`, `Echo=`, `PID=`
- [x] T-054 inotify watcher on `/run/systemd/ask-password/`, polled once per frame, new file seen within 50 ms
- [x] T-055 Secret buffer of fixed capacity, zeroised eagerly on reply, cancel, expiry, error and exit (release builds abort on panic); `PR_SET_DUMPABLE=0`, `LimitCORE=0`
- [x] T-056 Reply as one datagram on `Socket=`: `+` and the secret on Enter, `-` on Escape
- [x] T-057 Keyboard input through evdev: discovery from sysfs capabilities, exclusive grab only while a prompt is open and released within 50 ms, US keymap
- [x] T-058 Prompt in the theme's prompt region: message, masked field, `Echo=1` unmasked, rejection notice on a repeated `Id=`, prompt removed at `NotAfter=`
- [x] T-059 Splash integration and fail-open: the agent runs in the splash loop; an agent that cannot start exits 0 within 1 s so the console agent prompts; the console agent stands aside only while Fairing's agent is up
- [x] T-060 cargo-fuzz targets for the `ask.*` parser and the theme artefact, run in CI
- [x] T-061 Safety argument for zeroisation and no secret leak (manual node), lint against content-sized allocation in fairing-askpass
- [x] T-062 LUKS VM test: encrypted root, the prompt answered inside the splash, boot reaches greetd; agent-disabled variant boots through the console agent
- [x] T-063 DEPENDENCIES.md rows for the M3 crates; manual, README, AGENTS, SKILL, CHANGELOG
- [x] T-064 Adversarial review folded in
- [x] T-066 A key the parser reads that appears twice in `[Ask]` refuses the file: systemd 260 writes `Message=` raw after `Socket=` and `Echo=`, so a newline in a device label could smuggle in a second `Socket=`; fixture from the file systemd 260 wrote on the T490s (folded in from PR #6)
- [x] T-067 Reply only to a `Socket=` directly inside the question directory, never through a link (maintainer decision 2026-10-14, secure by design; folded in from PR #6)
- [x] T-065 M3 pull request reviewed and merged

## M2 — Boots on Bravais

- [x] T-031 Theme contract `contracts/fairing-theme.ncl` and the reference theme `themes/steelbore.ncl` (the built-in layout written out)
- [x] T-032 fairing-theme: artefact format (magic, version, postcard metadata, role-indexed pixel blob, 4 MiB bound checked before allocation), token lookup across every palette, compile rules for literal colours, foreign tokens, surface-coloured text, bar contrast and geometry; PNG decoding with size caps
- [x] T-033 Nickel evaluation in memory against the embedded contract with plain-text diagnostics, a 64 MiB worker stack and a 30 s deadline (`theme-tool` feature)
- [x] T-034 `fairing theme check|compile|inspect`; `preview --theme` for artefacts and sources; schema and describe rows; CLI tests in both feature sets
- [x] T-035 Compositor from a compiled theme: layout from the spec, role-indexed sprites, status visibility
- [x] T-036 Progress model: initrd estimate and first-boot curve, stage-2 `Manager.Progress` mapping, monotonic eased bar held below 1.00 until the handoff
- [x] T-037 Handoff and duration-cache files: bounded parsing, atomic writes, a stale handoff ignored
- [x] T-038 `fairing splash`: single-threaded loop, SIGTERM through signal-hook, READY=1 and STOPPING=1, journal lines with syslog priority, step-aside paths, failed-unit and maintenance exits
- [x] T-039 zbus client on its own thread (`dbus` feature): property caching off, method timeout, explicit system-bus socket, systemd's private socket refused, p2p fake manager in tests
- [x] T-040 NixOS module `steelbore.fairing`, build-time theme compile, three package variants (full, splash, initrd), flake outputs
- [x] T-041 module-eval check (unit directives, the FRN-SRS-031 negative property, Plymouth assertion), green under `nix flake check --no-build`
- [x] T-042 VM tests `boot.nix` and `failed-unit.nix` green (KVM in CI, or `tcg = true` locally); then their requirement markers
- [x] T-043 CI: feature-matrix lint and tests, size gate for the initrd binary, `nix` job
- [x] T-044 DEPENDENCIES.md rows for the M2 crates; accepted advisory RUSTSEC-2026-0292 and the malachite licence exception, both for the maintainer to confirm
- [x] T-045 Manual: splash and theme sections, Themes and Running under systemd chapters; README, AGENTS, SKILL, CHANGELOG
- [x] T-049 Adversarial review and research critique folded in: explicit handoff marker, READY=1 on every path, stage 2 timed from its own start, one re-open per frame, bounded D-Bus handshake, job start order for the status line, failed-unit baseline, emergency and rescue conflicts, private socket refused by identity, palette skipped not fatal in the splash, tint and image limits checked early, Nickel nesting bound, `fairing-handoff.service` (greetd is `Type=idle`), `boot-finished` exit, `release_ms` in the report, named missing arguments; from the TCG VM runs, the handoff held until logins are allowed (`After=systemd-user-sessions.service`) and a late page flip left in flight, its frames dropped until it lands (2 s stall bound); from the Codex review, flips queued without waiting so SIGTERM never waits on the display
- [x] T-050 Evaluate Nickel in a child process under memory and stack limits, so any runaway theme (unbounded recursion, a deep import) exits 2 instead of aborting; M2's mitigation is the 5 s deadline and the 256-level nesting bound on the theme file. Done: `fairing theme-worker`, a hidden verb, sets `RLIMIT_DATA` 1 GiB and `RLIMIT_CPU` 10 s and evaluates; the parent kills it at 7 s and reports a death as exit 2
- [x] T-051 A stage-2 splash with no D-Bus connection on a boot without greetd has nothing to end it but shutdown; decide a module-side stop (a oneshot after `multi-user.target`) or a time bound. Decided 2026-12-05 (maintainer): the module-side stop. `fairing-finished.service`, after `multi-user.target`, greetd and the handoff, writes `/run/fairing/finished` and stops the splash, which leaves as `boot-finished` (FRN-SRS-111, draft; VM test `vm-finished`)
- [x] T-052 (scheduled for M4 as P-045) Event-driven failure detection (systemd's `JobRemoved` and `PropertiesChanged` signals) so FRN-SRS-034's 1 s holds when PID 1 is slow: polled, a failure shows within 250 ms plus five property reads, inside 1 s only while each read takes under about 140 ms
- [x] T-046 G1 decisions: the FRN-SRS-032 amendment (handoff by stop, not `Conflicts=`); the FRN-SRS-010 wording and carrier; FRN-SRS-034 as a transition (failures already present at the first reading do not count); `PrivateTmp=disconnected` for FRN-SRS-093 (`yes` orders the splash after tmpfiles setup); the third unit of FRN-SRS-090 at M4; nickel-lang-core's licence and advisory; the stage-2 binary over 2.5 MiB (maintainer). Decided 2026-10-16: every amendment as proposed, the third and fourth units named in FRN-SRS-090, nickel-lang-core kept with the malachite licence exception and its advisories accepted, the 2.5 MiB ceiling on the initrd build only (T-091)
- [ ] T-047 Hardware run on the T490s with the module enabled: first frame, 30 Hz, added boot time (maintainer)
- [x] T-048 M2 pull request reviewed and merged

## M1 — Draws a frame

- [x] T-021 Vendor steelbore.toml byte-identically; build.rs generates the registered set and mono bindings with provenance, sibling and inventory checks
- [x] T-022 fairing-theme API: Role, Rgb (WCAG contrast), Theme, MonoRoles, two-stage resolver with base reporting, kernel command-line parser; golden tests against the TOML
- [x] T-023 fairing-render core: Size/Rect/Viewport (1920x1080 reference, uniform scale, letterbox), Frame with the one-place XRGB byte swap, canonical RenderError with errno classification
- [x] T-024 Compositor: canvas, built-in vector mark, capsule bar with border, percentage beside the bar, status line with ellipsis; bundled Inconsolata glyph cache and lerp blit
- [x] T-025 Backends: DRM/KMS (preferred mode, dumb buffers, page flip, poll with timeout, CRTC restore), fbdev (sysfs geometry, write_at, console save/restore, cursor-blink pause), memory; fallback chain with timings; Presenter with 30 Hz cadence, first-frame stat and re-acquire
- [x] T-026 fairing preview verb: flags, agent rule, dry run, PPM snapshot, structured report; PERMISSION_DENIED error code; schema and describe rows; CLI tests with Verifies markers
- [x] T-027 Font assets with REUSE sidecars and LICENSES/OFL-1.1.txt; .gitattributes binary declarations; deny.toml Zlib
- [x] T-028 DEPENDENCIES.md rows for every M1 crate, accepted advisory RUSTSEC-2026-0192, bundled-asset table; README, AGENTS, SKILL, CHANGELOG, NOTICE, manual chapter
- [x] T-029 Hardware run on the reference machine (ThinkPad T490s): `cargo test --workspace -- --ignored` on a free VT, both ignored tests green; 1920x1080, 5 s `preview`, 152 frames, none dropped: DRM first frame 20.5 ms at 30.06 Hz, fbdev 37.8 ms at 30.13 Hz (2026-10-14, kernel 7.2.10)
- [x] T-030 M1 pull request reviewed and merged

## M0 — Repository and posture

- [x] T-001 LICENSES/ with the GPL symlink and the CC-BY-SA-4.0 text; REUSE.toml for the lockfiles and SKILL.md
- [x] T-002 .gitattributes, .editorconfig, .gitignore (+ .agent-log.jsonl), rust-toolchain.toml, rustfmt.toml, deny.toml, .cargo/config.toml
- [x] T-003 Workspace Cargo.toml with shared metadata, lints and the §3.2 release-profile flag register; four crate stubs
- [x] T-004 xtask: requirement model and validator, Texinfo generator with --check
- [x] T-005 xtask: marker scanner, traceability matrix (JSON + Markdown), verdict rules, gate
- [x] T-006 xtask: §17.5 parser and §17.2 renderer with the Standard's worked example as a golden test
- [x] T-007 xtask: §6.5 check-eol over the index (git ls-files --eol), BOM and final-newline checks
- [x] T-008 doc/requirements.toml: 8 needs and 68 requirements transcribed from the PRD with the 2026-10-06 decisions
- [x] T-009 doc/fairing.texi shell, doc/Makefile, root Makefile, spacecraft.css; makeinfo builds with zero warnings
- [x] T-010 CLI skeleton: global flags, mode cascade, envelope, errors, diagnostics, schema, describe, --version
- [x] T-011 CLI integration tests with Verifies markers for FRN-SRS-080, 081, 082, 084, 085
- [x] T-012 README, AGENTS, CLAUDE, SKILL, CONTRIBUTING, SECURITY, COMPLIANCE, DEPENDENCIES, NOTICE, CHANGELOG
- [x] T-013 PLAN.md and TODO.md in §17.5 shape; cargo xtask progress renders them
- [x] T-014 .github/workflows/ci.yml: fmt, clippy, test, deny, audit, reuse, eol, texinfo, trace
- [x] T-015 flake.nix and packaging/default.nix
- [x] T-016 flake.lock generated and committed (nixos-unstable at 7fd4004, 2026-10-11)
- [x] T-017 PRD doc: open questions Q-1 to Q-7 recorded as answered 2026-10-06
- [x] T-018 Draft pull request open against main with CI green
- [ ] T-019 PROJECTS.md row added in the Projects repository (maintainer)
- [x] T-020 G1: requirements baselined by the maintainer (2026-10-16); 61 verified, 8 implemented until their figures are measured on the T490s (T-089)
