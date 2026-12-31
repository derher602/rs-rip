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
| ↓ | Open the downloads window: a tree of every download still to come, its formats and the songs of running ones, then the whole history. ↑ from the top closes it |
| Shift+↑↓ | Jump between your library, songs, albums and artists in the results |
| Space | Results: mark songs and albums, then Enter downloads all marked ones |
| Space, `a` | Choosing songs: tick one, tick all or none |
| Ctrl+W | Choosing songs from a playlist: get the whole albums of the ticked songs |
| Esc | Back (in results, unmarks everything first) |
| Ctrl+A | On an artist's page: choose to get all albums, singles and EPs |
| Ctrl+F | Download every link in a text file |
| Ctrl+T | Also get in Atmos what was just queued in Lossless |
| Ctrl+X | Cancel the highlighted download |
| Enter | In the downloads window: download again, or retry a failed one |
| Ctrl+R | Retry everything that failed, and restart the wrapper if it stopped |
| Ctrl+D | Details of one download |
| Ctrl+P | Settings: music folders, asking before pasted links, covers, parallel downloads, and converting |
| Ctrl+S | Sign in, or save a media-user-token |
| Ctrl+L | Logs |
| Ctrl+E | Damaged files, and checking for them |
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

- **Playlists:** pasting a single playlist link lists its songs, with the ones you already have
  unticked. Enter gets the ticked songs into the playlist's own folder (with all of them ticked,
  the whole playlist). Ctrl+W gets the whole album of every ticked song instead, each album
  once. Those albums are looked up one song at a time on Apple's public search, which limits
  how fast it may be asked, so a long playlist takes a while; Esc stops it. Songs whose album
  wasn't found are listed in the logs. Several links pasted at once are downloaded whole, as
  before.

The download panels count what was added since the queue was last empty, and what's running
and waiting, as in "2 of 5 done · 2 running · 1 waiting".

**Parallel downloads:** with this on (Settings, Ctrl+P), up to 3 downloads run at once. If Apple
says to slow down, the app goes to one at a time, and back after 5 quiet minutes. A single action
that adds 10 or more downloads (an artist's discography, many marked results, a list file) is a
big batch: the app suggests turning parallel downloads off for it, as that many requests at once
make it more likely that Apple limits you. `O` in that window does so.
Songs count as finished as soon as they are saved.

## Retries

A download that fails, or saves only some of its songs, is tried again by itself: after 10
seconds, then after 30 (twice as long when Apple says to slow down). amdl skips songs it already
saved, so only the missing ones are fetched. Songs that aren't available in that format, sign-in
problems and cancelled downloads are not retried. If it still fails, its row says
"Enter retries".

## Atmos and resolution

Apple's search doesn't say which songs have Dolby Atmos or how high their resolution is, so the
app asks amdl. This uses your sign-in and the wrapper and downloads nothing. It takes a few
seconds per album and is done when the highlight rests on a song or album for a moment, or when
an album's song list opens. The first 25 results are also checked by themselves, one album at a
time, while nothing is downloading.

- Results are in columns: artist, album, year and genre for songs; artist, year, tracks and
  genre for albums. Narrow windows leave out the genre first, then the album.
- Results show the best lossless resolution and `Atmos`, as in `24/192 Atmos` (24-bit, 192 kHz).
  For an album, that's the best of its songs.
- The song list shows each song's, with the album's best and "Atmos 12 of 14" at the top.
- Downloading only Lossless of something with Atmos says so, and Ctrl+T adds the Atmos download.
- Downloading Atmos of something without it warns that it will be skipped.
- Atmos files only play on Apple devices and some TVs and receivers; most other players, cars
  and Android phones can't play them properly. The first time in a session that you download
  only Atmos, the app says so, and `L` adds the same in Lossless. `N` stops it from asking again.

amdl prints its settings, including your login tokens, while checking. The app reads only the
lines about songs and formats, and doesn't log or show any of it.

## Your library

The app keeps an index of the songs already in your lossless and Atmos folders, read from their
tags. The first time, this takes a while for a large library (about half a minute for 6,000
songs on a hard disk). After that, only new and changed files are read. It is updated after
every download.

- The main page shows how many songs, albums and artists you have.
- Searches list matches from your library first, under IN YOUR LIBRARY.
- Results show `✓ L`, `✓ A` or `✓ L+A` for songs you have in lossless, Atmos or both, and
  `✓ AAC` for ones in amdl's AAC folder.
  Albums show `✓ 12/12` when complete and `◐ 3/12` when you have part of them.
- The song picker leaves songs you already have unticked.

Files that can't be read, such as empty ones from an interrupted download, are listed in the
logs (Ctrl+L).

amdl saves songs and covers so that only you can read them. Music servers such as Navidrome
run as their own user and would skip them, so after every download, and during library scans,
the app makes music files, covers and folders readable by others (as your umask allows, usually
644 and 755). It only adds read access and never removes anything.

## Playlists for Navidrome

These commands make playlists from songs you already have. They run without the wrapper, a
sign-in or a connection.

```sh
rs-rip --folder-playlist "/music/Road trip"                    # the songs in a folder
rs-rip --apple-library Library.xml                             # list your Apple playlists
rs-rip --apple-library Library.xml --playlist "Road trip"      # show one's songs, ✓ if you have them
rs-rip --apple-library Library.xml --write-playlists           # write them all
```

`Library.xml` is exported from Apple's Music app on a Mac (File > Library > Export Library) or from
iTunes on Windows. Songs are matched by artist and title, from the same album if possible, and ones
you don't have are left out. Like the rest of the library index, matching only sees `.m4a` files;
`--folder-playlist` takes other formats too.

The `.m3u8` files go to `Playlists` in your lossless folder, or to `--playlist-dir`. Paths in them are
relative, so they also work when Navidrome runs in a container, as long as it can see both the
playlists and the songs. Navidrome imports them at its next scan, and so does anything else that
reads `.m3u8` files. Run a command again to update its playlists. Playlist files that rs-rip didn't
make are never overwritten, and playlists you deleted in Apple Music are not removed here.

## Checking for damaged files

"Check all songs for decoding errors" in the settings (Ctrl+P) decodes every song in your lossless,
Atmos and AAC folders and lists the damaged ones. Ctrl+E shows the list: `S` starts or stops the
check, and `R` checks everything again. It needs [ffmpeg](https://ffmpeg.org), and only reads your
music: nothing is changed, deleted or downloaded.

- Results are remembered, so after the first time only new and changed files are checked. A check
  that was stopped, or cut off by quitting, carries on where it was.
- "Cut short" means the audio ends early. "4 errors, first at 0:54" means it plays to the end, but
  with bad spots, which may be inaudible or may make a player skip the song.
- The main page counts damaged songs, and library matches show a yellow `!` beside them in windows
  wide enough for the `✓` marks. They still count as songs you have.
- While downloads run, it checks one file at a time instead of four.
- If a song is cut off in your player but passes here, the player is the likely cause. A file that
  is short but says so itself, such as a preview, passes too.

Without the full screen app:

```sh
rs-rip --check-files                  # your music folders
rs-rip --check-files "/music/Album"   # a folder or file
rs-rip --check-files --recheck        # also what was checked before
```

`--skip-damaged` with the playlist commands above leaves out files that a check found damaged, and
uses another file of the same song if you have one.

## Covers

Covers are drawn as sharp images in kitty, Ghostty, WezTerm and foot, and as coloured blocks
everywhere else. That includes Konsole and terminals reached over SSH, which claim to show images
but don't. A note under the cover says why it's blocky. If covers still look wrong, set Covers to Blocks or Off in the settings (Ctrl+P).

## Converting

Settings (Ctrl+P) choose what lossless downloads become, with a note on why you'd want each:

| Choice | Good for |
|---|---|
| Keep ALAC | Apple's lossless files as they come |
| FLAC | Same quality, plays almost everywhere outside Apple's apps |
| MP3 | Plays on anything, at about a fifth of the size, losing some quality |
| AAC | Apple's own 256 kbps AAC, downloaded as is rather than converted. Small, ideal for phones |
| Opus | The best sound for its size, but older devices may not play it |
| WAV | Uncompressed, for editing or burning CDs |

FLAC, MP3, Opus and WAV use amdl's own conversion (`convert-*` in `config.yaml`), which needs
[ffmpeg](https://ffmpeg.org). That setting applies to every download, Atmos included. Atmos files
are lossy, so with `convert-skip-lossy-to-lossless: true` (the default) amdl leaves them alone
when converting to FLAC or WAV; converting to MP3 or Opus may turn them into stereo files. "Keep the original .m4a
files too" keeps Apple's files next to the converted ones; without them, the app can't tell which
songs you already have, as it only reads `.m4a` files. AAC downloads go to amdl's AAC folder
(`aac-save-folder`), and the format tabs say AAC instead of Lossless.

## Sign in

Ctrl+S asks for your Apple ID, password and two-factor code. The password goes straight to the
wrapper and is never saved. If it fails, your previous login is put back. Don't retry many times
in a row, because Apple may lock the account.

The same window has a Token field for amdl's `media-user-token`. amdl uses it for music videos,
lyrics and stations; the wrapper has its own login and doesn't read it. To get it, sign in at
music.apple.com in a browser and copy the value of its `media-user-token` cookie (in the
developer tools, under storage or application). Paste it into the field and press Enter: it is
saved in `config.yaml` and nowhere else, and shown only as dots.

## Files

| In `app/` | What |
|---|---|
| `config.yaml` | Settings for `amdl`, including the music folders |
| `settings.json` | Settings of this app |
| `history.json` | The last 1,000 downloads |
| `library.json` | The index of your music folders |
| `checks.json` | Which files were checked for damage, and what was found |
| `amdl.log`, `wrapper.log` | Logs of the current session |
| `rootfs/data/` | Your login |

**Never , EVER share `app/`.** `rootfs/data/` and `config.yaml`  as those contain your login and tokens. **The TUI never sends your credentials other than the wrapper (which sends it to Apple's servers). I am not reponsible for stolen credentials and its your reponsibility where your sensitive credentials are put.**
