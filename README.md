# NTS Radio for GTA VI (VODKA)

NTS 1 and NTS 2 live as real stations on the GTA VI radio wheel. Download the ready-to-install zip from the mod page: https://gta6-mods.fr/en/nts-live-radio/

```text
NTS Radio for GTA VI                                              v0.4.3
========================================================================

Unofficial fan mod. Not affiliated with or endorsed by NTS or Rockstar Games.

NTS 1 and NTS 2 as two real stations on the radio wheel, playing the NTS
live broadcasts.


WHAT YOU GET

- Two stations, NTS 1 and NTS 2, on the wheel after the game's own stations.
- Live audio from NTS's public streams, a few seconds behind the broadcast.
- The wheel shows the station tile, the name of the show that is on right
  now and the city it comes from. It follows the schedule as shows change.
- Real radio, not a player on top of the game: the sound goes through the
  game's own radio, so car speakers, distance, interiors and the game's
  music volume behave as they do for every other station.
- NPC cars and venues tune in too (10% per station by default).


REQUIREMENTS

- GTA VI, Xbox Series build 1.0.2.1, running on PC through VODKA
  0.7.0 to 0.9.2.
- VISE 0.9.0 or newer. No separate ViceHook needed since v0.4.2.
  Tested with VISE 0.9.0 + ViceHook 0.20.0. Reported working with
  Vodka 0.7.0 + VISE 0.9.1.
  ViceHook's own changelog warns that its DLL next to VISE's copy can
  crash the game at start. If that happens, remove mods\ViceHook.dll.
- An internet connection while you play: about 256 kbit/s per station.


INSTALL

1. Close the game.
2. Open the folder that holds vodka.exe.
3. Copy the "plugins" and "scripts" folders from this zip into it and let
   Windows merge them with the folders that are already there.
4. VODKA 0.9 and newer: in the launcher under Mods, VISE, make sure
   nts_radio.asi, vise-luau.asi and the script nts_radio_bridge.luau are
   on. A new mod profile starts with everything off.
5. Start the game, get in a car and open the radio wheel.

Only ViceHook, no VISE: copy the four files from plugins\ into mods\ and
leave the scripts folder out. The station tiles are untested on that setup.

Updating: close the game first, then replace the files. A running game
keeps the old version loaded.


SETTINGS

Open plugins\nts_radio.toml in a text editor. Changes apply at the next
game start.

  channels         [1], [2] or [1, 2]
  name_1, name_2   station names on the wheel
  volume_db        level against the game's stations (lower = quieter)
  world_share      percent of NPC cars and venues that get each NTS
                   station; 0 leaves the game's own choice untouched
  buffer_seconds   audio held ahead of the game, also the delay behind live
  logo_file_1/2    wheel tiles (square PNG); replace the two PNGs in
                   plugins\ to use your own
  verbose          more lines in the log

The mod also registers an "NTS Radio" page (volume, NPC share) with
ViceHook's menu, for setups that show plugin pages.


IF SOMETHING IS OFF

plugins\nts_radio.log says what the mod did.

- No NTS stations on the wheel: the first lines of the log say whether your
  game build matches. On any other build than 1.0.2.1 the mod stands down:
  no stations, no downloads, no crash.
- Stations play but have no name and no show text: the log says why
  ("text lookup"). Please report that line.
- Still no stations after a few minutes in the world: the log has a
  "still waiting" line. Please report it.
- Tiles are blank: vise-luau.asi or nts_radio_bridge.luau is switched
  off in the launcher (the log says so). On the very first start, start
  the game once more.
- Silent for a moment right after loading a save: the stream is filling
  its buffer.


UNINSTALL

From plugins\: nts_radio.asi, nts_radio.toml, nts_radio.log,
nts_logo_1.png, nts_logo_2.png.
From scripts\: nts_radio_bridge.luau and the nts_radio folder.


WHAT IT DOES NOT DO

- No game files are included, read or changed. The mod only works on the
  running game.
- Nothing is recorded or kept. It plays the public live streams
  (stream-relay-geo.ntslive.net) and reads the public schedule
  (nts.live/api/v2/live). No account, no tracking.


CREDITS AND LICENCE

NTS, the NTS logo and all broadcasts belong to NTS (https://www.nts.live).
If you like what you hear, that is where to support them.

The mod's own code is under the MIT licence (LICENSE.txt). Its source is in
the source folder; source\BUILDING.txt says how to build it. Licences of
the open-source parts it contains are in THIRD-PARTY-NOTICES.txt.


CHANGES

0.4.3  Checked against VODKA 0.9.2: it patches none of the game code the
       mod uses. The log now says when VISE's Luau plugin is off (VODKA
       0.9 mod profiles start with everything off), the reason tiles stay
       blank. Install steps for VODKA 0.9 mod profiles.
0.4.2  Stations now appear on setups where they never did: the player
       check passed only half of the 16-byte entity handle (thanks to the
       user who found it). Show text works without a separate ViceHook:
       when the host refuses the text hook, the mod hooks it itself.
       Logs why, if it still waits for the player after 3 minutes.
0.4.1  Holds the set volume when the game resets a station's level.
0.4.0  First public release.
```

## Building

```text
Building nts_radio.asi
======================

On Linux (Ubuntu 24.04 was used), from this folder:

    bash build.sh

The script installs the Rust toolchain and the MinGW-w64 cross compiler if
they are missing, builds for x86_64-pc-windows-gnu, and writes
dist/nts_radio.asi after checking that it is a 64-bit DLL with the expected
exports and no MinGW runtime DLL imports.

    cargo test

runs the host-side tests (audio ring, resampler, schedule parsing, wheel text
table, NPC share, tile bridge).

Everything that knows an address in the game is under src/engine and is
checked against build 1.0.2.1 before the mod does anything.
```
