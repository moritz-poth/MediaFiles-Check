#!/bin/bash
# Test lab: small Avid drives as disk images (real volumes in /Volumes – Media Composer sees them, a drive can run
# full) plus the Media Composer project that uses them. Reset brings back the same state in seconds.
#
#   scripts/lab.sh setup [OLD]   build the lab once; OLD = folder with the Media Composer seed (default ~/MFC-Testlab:
#                                golden/drives/MFC_A1|A2, golden/projects, foreign, clips)
#   scripts/lab.sh reset         clean state again: images, project, app state of both systems; mounts the drives
#   scripts/lab.sh start a|b     start the app as system A (LAB_A1, LAB_A2, LAB_SMALL) or B (LAB_B1, "EDIT-B")
#   scripts/lab.sh snapshot      keep the drives and the project as they are now as the clean state
#                                (e.g. after Media Composer rewrote databases)
#   scripts/lab.sh stop          eject the lab drives
#   scripts/lab.sh status
#   scripts/lab.sh fingerprint <name>   checksum of every file on the lab drives -> fp-<name>.txt
#
# What the clean state holds (each line = what it tests):
#   LAB_A1/<computer>.1   193 media of bin A1 + database         rebalancing (limit 100), exchange, everything
#   LAB_A2/<computer>.1   bin A2 minus 2 media (kept in aside/)  Check DBs (entries without file), missing media
#   LAB_A2/Projekt_A      4 copies of A1 media + 1 foreign file  duplicates by ID and by content, folder without DB
#   LAB_A2/Import         3 MXF from ffmpeg (no Avid fields)     unknown/foreign files, rename for Media Composer
#   LAB_B1/<computer>.1   complete bin A2 folder                 exchange A→B / B→A / request
#   LAB_SMALL             empty, 300 MB                          delivery split over several places, full drive
#   projects/MFC Test     bins A1, A2, AMA, Sequenzen            project links, used/unused, renders, mixdowns, AMA
set -eu

LAB="${MFC_LAB:-$HOME/MFC-Lab}"
REPO="$(cd "$(dirname "$0")/.." && pwd)"
BUNDLE="$REPO/dist/MediaFiles Check.app"
APP="$BUNDLE/Contents/MacOS/MediaFiles Check"
DRIVES="LAB_A1 LAB_A2 LAB_B1 LAB_SMALL"
DRIVES_A="LAB_A1,LAB_A2,LAB_SMALL"
DRIVES_B="LAB_B1"
LIMIT=100

die() { echo "✗ $*" >&2; exit 1; }
say() { echo "• $*"; }
mxf() { echo "/Volumes/$1/Avid MediaFiles/MXF"; }
mxfs() { find "$1" -maxdepth 1 -type f -iname '*.mxf' | sort; }

# everything that deletes checks this first: only inside a folder this script created
guard() { [ -f "$LAB/.mfc-lab" ] || die "$LAB ist kein Testlabor (Markierung .mfc-lab fehlt)."; }
inside() { case "$1" in "$LAB"/*) ;; *) die "Nicht im Testlabor: $1";; esac; }
quiet() {
  pgrep -x AvidMediaComposer >/dev/null && die "Media Composer läuft – bitte erst beenden."
  for s in a b; do
    local pid; pid="$(cat "$LAB/pid-$s" 2>/dev/null || true)"
    [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null && die "MediaFiles Check (System $(echo $s | tr ab AB)) läuft – bitte erst beenden."
  done
  return 0
}
size_of() { case "$1" in LAB_A1) echo 2g ;; LAB_SMALL) echo 300m ;; *) echo 1g ;; esac; }

detach_all() {
  for d in $DRIVES; do
    [ -d "/Volumes/$d" ] && { hdiutil detach "/Volumes/$d" -quiet || hdiutil detach "/Volumes/$d" -force -quiet; }
  done
  return 0
}
attach_all() {
  for d in $DRIVES; do
    hdiutil attach "$LAB/work/$d.sparseimage" -quiet
    [ -d "/Volumes/$d" ] || die "/Volumes/$d fehlt nach dem Mounten (ein anderes Laufwerk heißt schon so?)."
  done
}

setup() {
  local old="${1:-$HOME/MFC-Testlab}"
  [ -e "$LAB" ] && die "$LAB gibt es schon – zum Neuaufbau erst in den Papierkorb legen."
  [ -d "$old/golden/drives/MFC_A1" ] || die "Keine Media-Composer-Grundlage in $old/golden."
  for d in $DRIVES; do [ -d "/Volumes/$d" ] && die "/Volumes/$d ist schon gemountet."; done
  mkdir -p "$LAB/seed" "$LAB/golden" "$LAB/work" "$LAB/aside"
  touch "$LAB/.mfc-lab"
  # the seed: what Media Composer made once (bins + media) – never changed by a test
  cp -cR "$old/golden/drives" "$LAB/seed/drives"
  cp -cR "$old/golden/projects" "$LAB/seed/projects"
  cp -cR "$old/foreign" "$LAB/seed/foreign"
  [ -d "$old/clips" ] && cp -cR "$old/clips" "$LAB/seed/clips"
  say "Grundlage übernommen ($(find "$LAB/seed/drives" -iname '*.mxf' | wc -l | tr -d ' ') MXF-Dateien, Projekt, fremde MXF)."

  for d in $DRIVES; do
    hdiutil create -quiet -size "$(size_of $d)" -fs APFS -volname "$d" -type SPARSE "$LAB/golden/$d.sparseimage"
    hdiutil attach -quiet "$LAB/golden/$d.sparseimage"
    mkdir -p "$(mxf $d)"
  done
  local a1 a2 main
  a1="$(find "$LAB/seed/drives/MFC_A1/Avid MediaFiles/MXF" -mindepth 1 -maxdepth 1 -type d | head -1)"
  a2="$(find "$LAB/seed/drives/MFC_A2/Avid MediaFiles/MXF" -mindepth 1 -maxdepth 1 -type d | head -1)"
  main="$(basename "$a1")"
  cp -R "$a1" "$(mxf LAB_A1)/"
  cp -R "$a2" "$(mxf LAB_A2)/"
  # exchange: system B has the complete A2 folder (copied before A2 loses files)
  cp -R "$a2" "$(mxf LAB_B1)/"
  # Check DBs + missing media: two media of A2 are gone (into aside/, never deleted)
  mxfs "$(mxf LAB_A2)/$(basename "$a2")" | head -2 | while read -r m; do mv "$m" "$LAB/aside/"; done
  # duplicates: four A1 media again in a folder without database, plus a foreign file twice (no ID: by content)
  mkdir -p "$(mxf LAB_A2)/Projekt_A" "$(mxf LAB_A2)/Import"
  mxfs "$(mxf LAB_A1)/$main" | head -4 | while read -r m; do cp "$m" "$(mxf LAB_A2)/Projekt_A/"; done
  cp "$LAB/seed/foreign/"*.mxf "$(mxf LAB_A2)/Import/"
  cp "$LAB/seed/foreign/Fremd_DNxHR.mxf" "$(mxf LAB_A2)/Projekt_A/"
  for d in $DRIVES; do hdiutil detach -quiet "/Volumes/$d"; done
  say "Sauberer Stand gebaut (Images in $LAB/golden)."
  reset
}

reset() {
  guard; quiet
  ls "$LAB"/golden/*.sparseimage >/dev/null 2>&1 || die "Kein sauberer Stand – erst: scripts/lab.sh setup"
  detach_all
  for d in $DRIVES; do
    inside "$LAB/work/$d.sparseimage"
    rm -f "$LAB/work/$d.sparseimage"
    cp -c "$LAB/golden/$d.sparseimage" "$LAB/work/$d.sparseimage"
  done
  inside "$LAB/projects"
  rm -rf "$LAB/projects"
  cp -cR "${LAB}/golden-projects" "$LAB/projects" 2>/dev/null || cp -cR "$LAB/seed/projects" "$LAB/projects"
  attach_all
  for s in a b; do
    local h="$LAB/home-$s"
    inside "$h"
    rm -rf "$h"
    local dir="$h/Library/Application Support/MediaFiles Check"
    mkdir -p "$dir"
    # language, theme, settings tab, updates, rebalancing limit, checksums for Exchange on
    printf 'de\ndark\n0\nfinal\n%s\nchecksums\n' "$LIMIT" > "$dir/settings.txt"
    printf '%s' "$LAB/projects" > "$dir/projects-folder.txt"
    [ "${FRESH:-}" = 1 ] || touch "$dir/welcome-seen"
  done
  say "Zurückgesetzt und gemountet: $DRIVES. Grenze $LIMIT, Projekte in $LAB/projects."
  status
}

start() {
  guard
  [ -x "$APP" ] || die "Keine App in dist/ – erst scripts/build-mac-app.sh"
  local h="$LAB/home-$1" drives name
  case "$1" in
    a) drives="$DRIVES_A"; name="" ;;
    b) drives="$DRIVES_B"; name="EDIT-B" ;;
    *) die "start a oder start b" ;;
  esac
  [ -d "$h" ] || die "Erst: scripts/lab.sh reset"
  for d in ${drives//,/ }; do [ -d "/Volumes/$d" ] || die "/Volumes/$d ist nicht gemountet – scripts/lab.sh reset"; done
  # system A keeps the real computer name: Media Composer's own folder names match it
  open -n --env HOME="$h" --env MFC_LAB_DRIVES="$drives" --env MFC_LAB_COMPUTER="$name" "$BUNDLE"
  sleep 2
  pgrep -n -f "$APP" > "$LAB/pid-$1" || true
  say "System $(echo "$1" | tr ab AB) gestartet (Laufwerke $drives)."
}

snapshot() {
  guard; quiet
  for d in $DRIVES; do [ -d "/Volumes/$d" ] || die "/Volumes/$d ist nicht gemountet."; done
  detach_all
  for d in $DRIVES; do
    rm -f "$LAB/golden/$d.sparseimage"
    cp -c "$LAB/work/$d.sparseimage" "$LAB/golden/$d.sparseimage"
  done
  inside "$LAB/golden-projects"
  rm -rf "$LAB/golden-projects"
  cp -cR "$LAB/projects" "$LAB/golden-projects"
  attach_all
  say "Jetziger Stand ist der neue saubere Stand."
}

stop() { guard; detach_all; say "Lab-Laufwerke ausgeworfen."; }

fingerprint() {
  guard
  [ -n "${1:-}" ] || die "fingerprint <Name>"
  : > "$LAB/fp-$1.txt"
  for d in $DRIVES; do
    [ -d "/Volumes/$d" ] || continue
    (cd /Volumes && find "$d" -type f ! -name .DS_Store ! -path '*/.fseventsd/*' ! -path '*/.Spotlight-V100/*' ! -path '*/.Trashes/*' -print0 | sort -z | xargs -0 shasum -a 256) >> "$LAB/fp-$1.txt" 2>/dev/null || true
  done
  say "$(wc -l < "$LAB/fp-$1.txt" | tr -d ' ') Dateien → $LAB/fp-$1.txt"
}

status() {
  guard
  say "Labor: $LAB"
  for d in $DRIVES; do
    if [ -d "/Volumes/$d" ]; then
      echo "  $d:"
      find "$(mxf $d)" -mindepth 1 -maxdepth 1 -type d ! -name '.*' 2>/dev/null | sort | while read -r f; do
        echo "    $(basename "$f"): $(mxfs "$f" | wc -l | tr -d ' ') MXF$([ -f "$f/msmFMID.pmr" ] && echo ', Datenbank' || echo ', keine Datenbank')"
      done
    else
      echo "  $d: nicht gemountet"
    fi
  done
}

case "${1:-}" in
  setup) setup "${2:-}" ;;
  reset) reset ;;
  start) start "${2:-}" ;;
  snapshot) snapshot ;;
  stop) stop ;;
  status) status ;;
  fingerprint) fingerprint "${2:-}" ;;
  *) sed -n 2,26p "$0"; exit 1 ;;
esac
