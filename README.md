# rs-rip

A terminal app for searching Apple Music songs, albums and playlists in
lossless (ALAC) and Dolby Atmos.

## Install

rs-rip is a front end for two other projects, which you build yourself:
[apple-music-downloader](https://github.com/zhaarey/apple-music-downloader) (`amdl`), which
downloads, and the `lite` branch of [wrapper](https://github.com/SyngUp/wrapper/tree/lite), a
small local service that decrypts. Later versions will move to hiro, which doesn't need the
wrapper.

You need Linux on x86-64, an Apple Music subscription, and these tools: git, Rust
([rustup.rs](https://rustup.rs)), Go 1.23 or newer ([go.dev/dl](https://go.dev/dl/)), CMake, a C
compiler, wget and unzip. On Ubuntu or Debian:

```sh
sudo apt install git build-essential cmake wget unzip
```

The steps below put the three projects side by side, and `amdl` and the wrapper into `rs-rip/app/`.

**1. rs-rip**

```sh
git clone https://github.com/derher602/rs-rip.git
cd rs-rip
mkdir app
```

**2. amdl**, from inside `rs-rip`:

```sh
git clone https://github.com/zhaarey/apple-music-downloader.git ../apple-music-downloader
(cd ../apple-music-downloader && go build -o amdl .)
cp ../apple-music-downloader/amdl app/
cp ../apple-music-downloader/config.yaml.example app/config.yaml
```

The example config works as it is. Music goes to `app/AM-Lossless` and `app/AM-Atmos` until
you choose other folders in the app (Ctrl+P).

**3. The wrapper**, from inside `rs-rip`. It is built with Android's NDK, a 725 MB download
that unpacks to 2.3 GB:

```sh
git clone -b lite https://github.com/SyngUp/wrapper.git ../wrapper
cd ../wrapper
wget https://dl.google.com/android/repository/android-ndk-r23b-linux.zip
unzip -q android-ndk-r23b-linux.zip && rm android-ndk-r23b-linux.zip
mkdir -p build && cd build
cmake .. -DCMAKE_BUILD_TYPE=Release -DCMAKE_POLICY_VERSION_MINIMUM=3.5
make -j"$(nproc)"
cd ../../rs-rip
cp ../wrapper/wrapper-lite-rootless app/
cp -r ../wrapper/rootfs app/
```

`-DCMAKE_POLICY_VERSION_MINIMUM=3.5` is needed with CMake 4, which otherwise refuses a library
the wrapper uses.

**4. Allow the wrapper to run (Ubuntu 23.10 and newer).** The wrapper runs in its own small
sandbox, which Ubuntu only allows for programs with an AppArmor profile. From inside `rs-rip`:

```sh
sed "s|@APP_DIR@|$PWD/app|" apparmor/rs-rip-wrapper | sudo tee /etc/apparmor.d/rs-rip-wrapper >/dev/null
sudo apparmor_parser -r /etc/apparmor.d/rs-rip-wrapper
```

Without it, the wrapper stops with `uid_map: Operation not permitted`. Other systems can skip
this step.

**5. Install and start rs-rip:**

```sh
./install.sh
rs-rip
```

This builds the app, puts a copy next to `app/` and links it as `~/.local/bin/rs-rip`. If that
folder isn't in your `PATH`, the script says so. Run it again after updating the code. Don't move
the project folder without running it again, and the AppArmor step too.

The first time, the app asks you to sign in (see [Sign in](#sign-in)), then starts the wrapper
by itself whenever it runs.

**Updating:** run `git pull` in each of the three folders, rebuild amdl and the wrapper as in
steps 2 and 3 (`go build ...` and `make` in `../wrapper/build`), then from inside `rs-rip`:

```sh
cp ../apple-music-downloader/amdl ../wrapper/wrapper-lite-rootless app/
cp -r ../wrapper/rootfs/system/. app/rootfs/system/
./install.sh
```

This keeps your config, history and login (`app/rootfs/data`).

## Use

Type a search, or paste links to start them right away. Enter on an artist lists their songs
and albums, and Enter on an album lets you choose songs. The bar at the top shows whether the
wrapper is ready, and the main keys. It works best in a window of at least 60×18; smaller
ones hide some parts, and the top bar says so.

| Key | Does |
|---|---|
| Enter | Search, open or download |
| Tab, ← → | Switch between Lossless, Atmos and both (← → in windows; in the search box they move the cursor) |
| ↓ | Open the downloads window: every song of running downloads, then the whole history. ↑ from the top closes it |
| Shift+↑↓ | Jump between your library, songs, albums and artists in the results |
| Space | Results: mark songs and albums, then Enter downloads all marked ones |
| Space, `a` | Choosing songs: tick one, tick all or none |
| Esc | Back (in results, unmarks everything first) |
| Ctrl+A | On an artist's page: choose to get all albums, singles and EPs |
| Ctrl+F | Download every link in a text file |
| Ctrl+T | Also get in Atmos what was just queued in Lossless |
| Ctrl+X | Cancel the highlighted download |
| Enter | In the downloads window: download again, or retry a failed one |
| Ctrl+R | Retry everything that failed, and restart the wrapper if it stopped |
| Ctrl+D | Details of one download |
| Ctrl+P | Settings: music folders, asking before pasted links, and covers |
| Ctrl+S | Sign in |
| Ctrl+L | Logs |
| Ctrl+U | Clear the search box |
| Ctrl+C | Quit |

It also works without the full screen app. Quote links that contain a `?`:

```sh
rs-rip --album "After Hours"
rs-rip --atmos "https://music.apple.com/us/album/1499378108?i=1499378125"
rs-rip --file list.txt
rs-rip --help
```

## Downloading many things

- **Marking:** in results or on an artist's page, Space marks a song or album (`●`). Enter
  downloads everything marked.
- **List files:** a text file with one or more Apple Music links per line. Blank lines and
  anything after `#` are skipped. Use `rs-rip --file list.txt`, or Ctrl+F in the app.
  Artist links in a list are skipped; open those from the search box.
- **Everything by an artist:** on an artist's page, Ctrl+A asks what to get: albums, singles
  and EPs, whether to skip clean versions that have an explicit twin, and whether to skip
  albums you already have complete. It shows how many downloads that makes before starting.

The download panels count what was added since the queue was last empty, as in "2 of 5 done".
Songs count as finished as soon as they are saved.

## Retries

A download that fails, or saves only some of its songs, is tried again by itself: after 10
seconds, then after 30 (twice as long when Apple says to slow down). amdl skips songs it already
saved, so only the missing ones are fetched. Songs that aren't available in that format, sign-in
problems and cancelled downloads are not retried. If it still fails, its row says
"Enter retries".

## Atmos

Apple's search doesn't say which songs have Dolby Atmos, so the app asks amdl. This uses your
sign-in and the wrapper and downloads nothing. It takes a few seconds per album and is done when
the highlight rests on a song or album for a moment, or when an album's song list opens.

- Results show `Atmos` next to songs and albums that have it.
- The song list shows which songs have it, and "Atmos 12 of 14" at the top.
- Downloading only Lossless of something with Atmos says so, and Ctrl+T adds the Atmos download.
- Downloading Atmos of something without it warns that it will be skipped.

amdl prints its settings, including your login tokens, while checking. The app reads only the
lines about songs and formats, and doesn't log or show any of it.

## Your library

The app keeps an index of the songs already in your lossless and Atmos folders, read from their
tags. The first time, this takes a while for a large library (about half a minute for 6,000
songs on a hard disk). After that, only new and changed files are read. It is updated after
every download.

- The main page shows how many songs, albums and artists you have.
- Searches list matches from your library first, under IN YOUR LIBRARY.
- Results show `✓ L`, `✓ A` or `✓ L+A` for songs you have in lossless, Atmos or both.
  Albums show `✓ 12/12` when complete and `◐ 3/12` when you have part of them.
- The song picker leaves songs you already have unticked.

Files that can't be read, such as empty ones from an interrupted download, are listed in the
logs (Ctrl+L).

amdl saves songs and covers so that only you can read them. Music servers such as Navidrome
run as their own user and would skip them, so after every download, and during library scans,
the app makes music files, covers and folders readable by others (as your umask allows, usually
644 and 755). It only adds read access and never removes anything.

## Covers

Covers are drawn as sharp images in kitty, Ghostty, WezTerm and foot, and as coloured blocks
everywhere else. That includes Konsole and terminals reached over SSH, which claim to show images
but don't. A note under the cover says why it's blocky. If covers still look wrong, set Covers to Blocks or Off in the settings (Ctrl+P).

## Sign in

Ctrl+S asks for your Apple ID, password and two-factor code. The password goes straight to the
wrapper and is never saved. If it fails, your previous login is put back. Don't retry many times
in a row, because Apple may lock the account.

## Files

| In `app/` | What |
|---|---|
| `config.yaml` | Settings for `amdl`, including the music folders |
| `settings.json` | Settings of this app |
| `history.json` | The last 1,000 downloads |
| `library.json` | The index of your music folders |
| `amdl.log`, `wrapper.log` | Logs of the current session |
| `rootfs/data/` | Your login |

**Never , EVER share `app/`.** `rootfs/data/` and `config.yaml`  as those contain your login and tokens. **The TUI never sends your credentials other than the wrapper (which sends it to Apple's servers). I am not reponsible for stolen credentials and its your reponsibility where your sensitive credentials are put.**
