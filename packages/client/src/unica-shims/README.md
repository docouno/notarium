# Temporary Unica shims (`unica-shims/`)

This directory isolates minimal, temporary workarounds for verified `@docouno/unica`
gaps discovered while building Notarium v1 screens.

## Current shims

_None — all Wave 1 shims (`AppShellRailItem`, `CommandPalette`, `CommandTrigger`,
`SectionNavList`, `NeutralRadioCards`, `lucideAdapter`) were retired after landing
upstream in `@docouno/unica` (`7ce664d`)._

## Rules

1. Every file added here MUST map to a verified upstream gap with a clear removal
   condition once the component or API ships in `@docouno/unica`.
2. Shims MUST compose existing `@docouno/unica` primitives and semantic CSS custom
   properties only — zero raw `#hex` literals, zero `[data-theme]` selectors, and
   zero overrides of Unica color or contrast tokens.
3. Never place Notarium-specific domain components here (those belong in `features/`
   or `widgets/`).
4. Delete each shim as soon as the corresponding upstream fix lands in `@docouno/unica`.
