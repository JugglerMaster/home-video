# home-video

A home video library: a web server that collects, indexes, and streams videos
from local folders and YouTube, running as a single Docker container on NASOMV.

## Agent skills

### Issue tracker

Issues are tracked in this repo's GitHub Issues (via the `gh` CLI). See `docs/agents/issue-tracker.md`.

### Domain docs

Single-context: `GLOSSARY.md` at the root + `docs/adr/`. See `docs/agents/domain.md`.

## When stuck

Switch from guessing to evidence at the first repeated guess.

1. **Tight loop**: build the smallest pass/fail probe — a failing test, a one-command repro, or a scripted probe. It must go _red_ on the bug and _green_ on the fix.
2. **One change per run**: record the command, output, and hypothesis; change one variable, rerun, and keep or discard the hypothesis on evidence.
3. **Widen the search**: grep the whole repo (code, docs, logs, config), follow the call chain to the OS/library boundary, and use web search for external tool behaviour (`ffmpeg`, `yt-dlp`, Docker, Axum) when the answer is outside this repo.
4. **Pull in concrete data**: reproduce with real inputs, capture raw logs and process/container state, and compare a known-good case against the failing one.
5. **Prove it**: rerun the tight loop, then the full suite, then deploy. Report the failing signal, the root cause, and the check that went green.

## Reference

- `SPEC.md` — full specification.
- `PLAN.md` — phased tracer-bullet build plan.
