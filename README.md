# Horizonmatica+

The same mod as [Horizonmatica](https://github.com/keksi2k/horizonmatica) by **keksi2k**
([registry page](https://playhorizon.dev/mods/horizonmatica)), rewritten to use only Horizon's public mod API, so it
runs on newer Horizon builds (Minecraft: Java Edition 26.4.1; built against `fe2aeab`, checked on Nightly 2026-12-24,
`ee172b7`). Mod id: `horizonmatica_plus`, version 0.6.3, mod API 0.2.

Load `.litematic` schematics as a ghost overlay, check what is built against them, save areas, see the material list,
and let the printer place blocks for you.

**If keksi2k keeps updating the original Horizonmatica for current Horizon builds, this mod will be removed**, so
the registry doesn't carry two copies of the same mod. Please report problems with this version here, not to keksi2k.

## How it differs from the original

The original reaches into the game's own code, so it works on exactly one Horizon build (Horizonmatica 0.5.5 is made
for 26.3, Nightly 2026-12-06). This version uses only the mod API, which carries forward across builds. That costs a
few things:

- **Printer:** blocks that face a direction are placed only when you stand on the side that gives that facing (it
  looks where a player really could). In survival it takes blocks from the hotbar, as the original does.
- **Overlay:** chests, signs and banners show as coloured boxes instead of their models, and the overlay shares the
  view's drawing budget with other mods, so a very large schematic is drawn nearest-first, a part at a time.
- **Default keys:** F7 menu, End rendering, Insert printer, Delete material list, `\` move mode, PgUp/PgDn/Home
  layers (the original's M, V, K, J and N clash with maps, voice chat and other mods). All can be changed in
  Options › Controls.
- **Its own id and data folder** (`horizonmatica_plus`), so it can't be mixed up with the original.

## What it does and doesn't do

- **Network:** none of its own. The printer clicks like a player, through the game's normal packets.
- **Files:** reads and writes schematics in the game folder's `schematics/` and its settings in
  `horizon-mods/.horizon-mod-data/horizonmatica_plus/`.

## Multiplayer warning

A schematic printer places blocks for you. Many servers forbid that or flag it with their anticheat: check a server's
rules before using the printer there.

## Layout

- `mod/`: the source, exactly as packed in the release's `.hmod`.
- `build-logs/`: the exact-SDK build proof for each release.

## Licence

MIT, as the original: keksi2k's copyright and licence are kept in `LICENSE`. The changes are by roman25565, under the
same licence.
