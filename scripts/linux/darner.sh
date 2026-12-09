#!/usr/bin/env bash
# Starts darner.exe under Proton with umu-run, with the settings docs/linux-proton.md gives:
#
#   - VKD3D_DISABLE_EXTENSIONS=VK_NV_raw_access_chains (the Xid 13 / Xid 109 hangs), added to
#     whatever you have set there already;
#   - NVIDIA's shader disk cache and vkd3d-proton's cache in folders of their own, so pipelines
#     are not compiled again at every run. Each one is left alone if you set it yourself.
#
#   darner.sh [options] <game_scarlett_master.exe> [NAME=VALUE ...] [darner play arguments ...]
#
#   --exe <darner.exe>     default: darner.exe in the current folder
#   --prefix <folder>      the Wine prefix; default: $WINEPREFIX, else ~/Games/darner-prefix
#   --proton <folder>      default: $PROTONPATH, else Steam's "Proton - Experimental"
#   --cache <folder>       the two shader caches; default: ~/.cache/darner
#   --dry-run              print the command and the settings, start nothing
#
# Darner switches go to "darner play" as --set: darner play drops DARNER_* variables it did not
# set itself, so a variable in the environment alone is not seen. Give them as NAME=VALUE after
# the game's exe, or leave them in the environment: both become --set NAME=VALUE (one given
# on the command line wins over the environment). Everything else after the game's exe is
# handed to "darner play" as it is, for example: --dlss off --no-framegen-ready
#
# Needs umu-run (umu-launcher). Use your own dump of the game.
set -euo pipefail

usage() { sed -n '2,23p' "$0" | sed 's/^# \{0,1\}//'; }
die() { echo "darner.sh: $*" >&2; exit 2; }

exe=darner.exe
prefix=${WINEPREFIX:-$HOME/Games/darner-prefix}
proton=${PROTONPATH:-$HOME/.local/share/Steam/steamapps/common/Proton - Experimental}
cache=$HOME/.cache/darner
dry=0
while (($#)); do
    case $1 in
        --exe) exe=${2:?--exe needs a path}; shift 2 ;;
        --prefix) prefix=${2:?--prefix needs a folder}; shift 2 ;;
        --proton) proton=${2:?--proton needs a folder}; shift 2 ;;
        --cache) cache=${2:?--cache needs a folder}; shift 2 ;;
        --dry-run) dry=1; shift ;;
        -h | --help) usage; exit 0 ;;
        --) shift; break ;;
        -*) die "not an option: $1 (darner play's own arguments go after the game's exe)" ;;
        *) break ;;
    esac
done
(($#)) || { usage >&2; exit 2; }
game=$1
shift

[[ -f $exe ]] || die "no darner.exe at $exe: give it with --exe"
[[ -f $game ]] || die "no game exe at $game"
if ((!dry)); then
    command -v umu-run >/dev/null || die "umu-run is not on the PATH: install umu-launcher"
    [[ -d $proton ]] || die "no Proton at $proton: give it with --proton or PROTONPATH"
fi

# Switches: NAME=VALUE arguments first, then DARNER_* of the environment not named there.
sets=()
rest=()
named=" "
after_set=0
for arg in "$@"; do
    if ((after_set)); then
        # The value of the caller's own --set: handed on as it is, its name taken.
        rest+=("$arg")
        after_set=0
        [[ $arg =~ ^(DARNER_[A-Z0-9_]+)= ]] && named+="${BASH_REMATCH[1]} "
    elif [[ $arg =~ ^(DARNER_[A-Z0-9_]+)=(.*)$ ]]; then
        sets+=(--set "$arg")
        named+="${BASH_REMATCH[1]} "
    else
        rest+=("$arg")
        [[ $arg == --set ]] && after_set=1
        [[ $arg =~ ^--set=(DARNER_[A-Z0-9_]+)= ]] && named+="${BASH_REMATCH[1]} "
    fi
done
while IFS='=' read -r name value; do
    [[ $name =~ ^DARNER_[A-Z0-9_]+$ ]] || continue
    [[ $named == *" $name "* ]] && continue
    sets+=(--set "$name=$value")
done < <(env | grep '^DARNER_' || true)

# The extension that hangs NVIDIA cards, added to the caller's own list.
off=VK_NV_raw_access_chains
case ",${VKD3D_DISABLE_EXTENSIONS:-}," in
    *",$off,"*) ;;
    ",,") export VKD3D_DISABLE_EXTENSIONS=$off ;;
    *) export VKD3D_DISABLE_EXTENSIONS="$VKD3D_DISABLE_EXTENSIONS,$off" ;;
esac

# The caches: under 4 GiB (a larger size left NVIDIA's unwritten), never cleaned by the driver.
export __GL_SHADER_DISK_CACHE=${__GL_SHADER_DISK_CACHE:-1}
export __GL_SHADER_DISK_CACHE_PATH=${__GL_SHADER_DISK_CACHE_PATH:-$cache/nvidia}
export __GL_SHADER_DISK_CACHE_SIZE=${__GL_SHADER_DISK_CACHE_SIZE:-4294967295}
export __GL_SHADER_DISK_CACHE_SKIP_CLEANUP=${__GL_SHADER_DISK_CACHE_SKIP_CLEANUP:-1}
export VKD3D_SHADER_CACHE_PATH=${VKD3D_SHADER_CACHE_PATH:-$cache/vkd3d}
export GAMEID=${GAMEID:-umu-default}
export WINEPREFIX=$prefix
export PROTONPATH=$proton

cmd=(umu-run "$exe" play "$game" "${sets[@]}" "${rest[@]}")
if ((dry)); then
    for v in GAMEID WINEPREFIX PROTONPATH VKD3D_DISABLE_EXTENSIONS VKD3D_SHADER_CACHE_PATH \
        __GL_SHADER_DISK_CACHE __GL_SHADER_DISK_CACHE_PATH __GL_SHADER_DISK_CACHE_SIZE \
        __GL_SHADER_DISK_CACHE_SKIP_CLEANUP; do
        printf '%s=%q\n' "$v" "${!v}"
    done
    printf '%q ' "${cmd[@]}"
    echo
    exit 0
fi
mkdir -p "$__GL_SHADER_DISK_CACHE_PATH" "$VKD3D_SHADER_CACHE_PATH" "$prefix"
echo "darner.sh: logs are in $prefix/drive_c/users/steamuser/AppData/Local/darner/logs"
exec "${cmd[@]}"
