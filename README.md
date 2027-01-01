# rs-rip

A terminal app for searching Apple Music songs, albums and playlists in
lossless (ALAC) and Dolby Atmos.

## Install

rs-rip is a front end for [Hiro](https://github.com/SyngUp/Hiro), a Python program that signs
in to Apple Music and downloads. `install.sh` sets Hiro up for you, in its own Python
environment inside `rs-rip/app/`.

You need Linux, an Apple Music subscription, and these tools: git, Rust
([rustup.rs](https://rustup.rs)), Python 3.11 or newer with `venv`, and
[ffmpeg](https://ffmpeg.org) for converting and for checking files. On Ubuntu or Debian:

```sh
sudo apt install git python3 python3-venv ffmpeg
```

Then:

```sh
git clone https://github.com/derher602/rs-rip.git
cd rs-rip
./install.sh
rs-rip
```

This builds the app, installs Hiro into `app/hiro`, puts a copy of the app next to `app/` and
links it as `~/.local/bin/rs-rip`. If that folder isn't in your `PATH`, the script says so. Don't
move the project folder without running it again. To use a Hiro you installed yourself, set
`HIRO_PATH` to its `hiro` command.

The first time, the app asks you to sign in (see [Sign in](#sign-in)). Music goes to
`app/AM-DL downloads` and `app/AM-DL-Atmos downloads` until you choose other folders in the app
(Ctrl+P).

**Updating:** `git pull`, then `./install.sh` again. This keeps your settings, history and
sign-in. Hiro stays at the version `install.sh` names; `HIRO_VERSION=<commit or tag> ./install.sh`
installs another.

**Coming from amdl and the wrapper:** the music folders and country in `app/config.yaml` are taken
over the first time rs-rip starts, into `app/config.json`. Songs are saved with the same folders
and names as before (`Artist/Album/02. Title.m4a`), so your library stays as it is. Hiro has its
own sign-in, so sign in once more. After that, amdl, the wrapper, `config.yaml` and `rootfs/` in
`app/` are no longer used and can be deleted, along with the AppArmor profile
(`/etc/apparmor.d/rs-rip-wrapper`) if you added it.

## Use

Type a search, or paste links to start them right away. Enter on an artist lists their songs
and albums, and Enter on an album lets you choose songs. The bar at the top shows whether you
are signed in and ready, and the main keys. It works best in a window of at least 60×18; smaller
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
| Ctrl+F | Download every link in a text file, or choose from the playlists in an exported `Library.xml` |
| Ctrl+T | Also get in Atmos what was just queued in Lossless |
| Ctrl+X | Cancel the highlighted download |
| Enter | In the downloads window: download again, or retry a failed one |
| Ctrl+R | Retry everything that failed, and look for Hiro again if it was missing |
| Ctrl+D | Details of one download |
| Ctrl+P | Settings: music folders, asking before pasted links, covers, parallel downloads, naming Atmos albums, and converting |
| Ctrl+S | Sign in |
| Ctrl+L | Logs |
| Ctrl+E | Damaged files, and checking for them |
| Ctrl+U | Clear the search box |
| Ctrl+C | Quit |

It also downloads without the full screen app, showing Hiro's progress. Quote links that
contain a `?`:

```sh
rs-rip --atmos "https://music.apple.com/us/album/1499378108?i=1499378125"
rs-rip --file list.txt
rs-rip --all-albums "https://music.apple.com/us/artist/1234567"   # everything by an artist
rs-rip "https://music.apple.com/us/album/1499378108" -- --artwork-size 3000   # options for Hiro
rs-rip --album "After Hours"     # opens the app with this search
rs-rip --help
```

## Downloading many things

- **Marking:** in results or on an artist's page, Space marks a song or album (`●`). Enter
  downloads everything marked.
- **List files:** a text file with one or more Apple Music links per line. Blank lines and
  anything after `#` are skipped. Use `rs-rip --file list.txt`, or Ctrl+F in the app.
  In the app, artist links in a list are skipped; open those from the search box. On the
  command line they need `--all-albums`.
- **Everything by an artist:** on an artist's page, Ctrl+A asks what to get: albums, singles
  and EPs, whether to skip clean versions that have an explicit twin, and whether to skip
  albums you already have complete. It shows how many downloads that makes before starting.

- **Playlists:** pasting a single playlist link lists its songs, with the ones you already have
  unticked. Hiro looks at every song to list them, so a long playlist takes a minute or two. Enter gets the ticked songs into the playlist's own folder (with all of them ticked,
  the whole playlist). Ctrl+W gets the whole album of every ticked song instead, each album
  once. Those albums are looked up one song at a time on Apple's public search, which limits
  how fast it may be asked, so a long playlist takes a while; Esc stops it. Songs whose album
  wasn't found are listed in the logs. Several links pasted at once are downloaded whole, as
  before.

- **Your own playlists:** Hiro can only read what's in Apple's catalog, not your library, so
  links such as `music.apple.com/library/playlist/p.…` don't work. There are two ways round it:
  - In Apple Music, use Share Playlist > Copy Link and paste that link (it has `pl.u-` in it).
    It works like any other playlist link above.
  - Export your library (File > Library > Export Library in the Music app on a Mac, or in
    iTunes on Windows) and open the `Library.xml` with Ctrl+F. It lists your playlists, with
    how many of their songs you have. Type to find one, and Enter to choose its songs. Enter
    then looks up each ticked song on Apple's public search, a few a minute, and downloads it
    into its album's folder as usual. Ctrl+W gets the whole albums instead. Songs that aren't
    on Apple Music, such as your own uploads, are listed in the logs. To get the playlists
    themselves as files, see "Playlists for Navidrome" below.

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
seconds, then after 30 (twice as long when Apple says to slow down). Songs that were already saved
count as done and aren't fetched again, so only the missing ones are. Songs that aren't available in that format, sign-in
problems and cancelled downloads are not retried. If it still fails, its row says
"Enter retries".

## Atmos and resolution

Apple's search doesn't say which songs have Dolby Atmos or how high their resolution is, so the
app asks Hiro, which lists the streams Apple offers. This uses your sign-in and downloads nothing. It takes a few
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
- Atmos songs are tagged with the album "Album (Atmos)", and the same for the name it's sorted by,
  so that players such as Navidrome don't mix them with the lossless album, whose tags are
  otherwise the same. Only the tags change, in the room Hiro leaves after them: the audio isn't
  touched. Atmos songs you had from before get the same once, in the background after the app
  starts (the logs, Ctrl+L, say how many). The library still sees them as the same album. To
  turn it off, untick "Name Atmos albums" in the settings (Ctrl+P). Songs that were renamed
  already stay as they are.

## Your library

The app keeps an index of the songs already in your lossless and Atmos folders, read from their
tags. The first time, this takes a while for a large library (about half a minute for 6,000
songs on a hard disk). After that, only new and changed files are read. It is updated after
every download.

- The main page shows how many songs, albums and artists you have.
- Searches list matches from your library first, under IN YOUR LIBRARY.
- Results show `✓ L`, `✓ A` or `✓ L+A` for songs you have in lossless, Atmos or both, and
  `✓ AAC` for ones in the AAC folder.
  Albums show `✓ 12/12` when complete and `◐ 3/12` when you have part of them.
- The song picker leaves songs you already have unticked.
- Converted FLAC, MP3, Opus and WAV files count too. Their tags are read with ffprobe, which is a
  little slower the first time.

Files that can't be read, such as empty ones from an interrupted download, are listed in the
logs (Ctrl+L).

Hiro saves songs so that only you can read them. Music servers such as Navidrome
run as their own user and would skip them, so after every download, and during library scans,
the app makes music files, covers and folders readable by others (as your umask allows, usually
644 and 755). It only adds read access and never removes anything.

## Playlists for Navidrome

These commands make playlists from songs you already have. They run without Hiro, a sign-in or a
connection.

```sh
rs-rip --folder-playlist "/music/Road trip"                    # the songs in a folder
rs-rip --apple-library Library.xml                             # list your Apple playlists
rs-rip --apple-library Library.xml --playlist "Road trip"      # show one's songs, ✓ if you have them
rs-rip --apple-library Library.xml --write-playlists           # write them all
```

`Library.xml` is exported from Apple's Music app on a Mac (File > Library > Export Library) or from
iTunes on Windows. Songs are matched by artist and title, from the same album if possible, and ones
you don't have are left out.

The `.m3u8` files go to `Playlists` in your lossless folder, or to `--playlist-dir`. Paths in them are
relative, so they also work when Navidrome runs in a container, as long as it can see both the
playlists and the songs. Navidrome imports them at its next scan, and so does anything else that
reads `.m3u8` files. Run a command again to update its playlists. Playlist files that rs-rip didn't
make are never overwritten, and playlists you deleted in Apple Music are not removed here.

## Checking for damaged files

"Check all songs for decoding errors" in the settings (Ctrl+P) decodes every song in your lossless,
Atmos and AAC folders and lists the damaged ones. Ctrl+E shows the list: `S` starts or stops the
check, `R` checks everything again, and `Enter` or `A` downloads the highlighted song or all of
them again (see below). It needs [ffmpeg](https://ffmpeg.org). The check only reads your music:
nothing is changed, deleted or downloaded unless you ask for it.

- Results are remembered, so after the first time only new and changed files are checked. A check
  that was stopped, or cut off by quitting, carries on where it was.
- "Cut short" means the audio ends early. "4 errors, first at 0:54" means it plays to the end, but
  with bad spots, which may be inaudible or may make a player skip the song.
- "invalid element channel count" usually comes from a fault in how Apple packaged the song: a
  frame is missing a few bytes, and a strict decoder drops about a tenth of a second there. Most
  players play through it. Hiro repairs this in new downloads.
- If a song plays fine to you, `I` in Ctrl+E stops listing it, and `Shift+I` does so for all of
  them. It also stops counting as damaged for `--export-damaged`, `--skip-damaged` and
  `--redownload-damaged`. If the file changes, it's checked and listed again. `U` lists all of
  them again.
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
rs-rip --export-damaged damaged.csv   # save the list of damaged songs
rs-rip --redownload-damaged           # download the damaged songs again
rs-rip --redownload-damaged "/music/Album"   # only the ones in a folder, or one file
```

`--export-damaged` lists what earlier checks of your music folders found, with the artist, title,
album, format, problem and file. A name ending in `.csv` makes a table for a spreadsheet, and any
other name makes plain text. It doesn't replace a file that is already there.

### Downloading damaged songs again

Hiro doesn't write over a file that is already there, so rs-rip moves each damaged file out of the way first,
renaming `03. Song.m4a` to `03. Song.m4a.damaged`. Once the download ends:

- If a new file was saved in its place, the damaged one is deleted.
- If not, because the song failed, was stopped or isn't on Apple Music any more, the damaged file is
  put back as it was.

The new files are then checked, so the list only shows what is still damaged. Songs are found on
Apple Music by the album id that Hiro (and amdl before it) writes in their tags, and by their disc and track number, so
files that came from elsewhere, or whose tags lack the id, can't be downloaded again. They are
listed in the logs (Ctrl+L) or printed, and stay as they are. A song is downloaded again in the
format it is in: Atmos as Atmos, AAC as AAC, and a converted song is converted again.

If rs-rip is killed partway (not just quit or stopped with Ctrl+C), a `.damaged` file may be left
behind. The next time rs-rip starts, at least two hours later, it puts such a file back if its song
is missing. If a new file is there instead, the logs (Ctrl+L) say so, and the `.damaged` copy can be
deleted once the new one plays.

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

FLAC, MP3, Opus and WAV are made by rs-rip with [ffmpeg](https://ffmpeg.org) once a download
ends, keeping the tags and, for FLAC and MP3, the cover. Only lossless downloads are converted;
Atmos files stay as they are. A converted file that is already there isn't replaced: getting a
song again that you have converted counts it as already downloaded. "Keep the original .m4a files
too" keeps Apple's files next to the converted ones. Converted songs keep Apple's album id in an
`APPLE_ALBUM_ID` tag (WAV can't hold it), so the library and downloading damaged songs again work
with them too. AAC downloads go to the AAC folder (`AM-DL-AAC downloads` in `app/`), and the format
tabs say AAC instead of Lossless.

## Sign in

Ctrl+S asks for your Apple ID and password, then for the two-factor code Apple sends to your
devices. The first time, Hiro makes a device identity for your account in `app/hiro-state`, which
is kept for later sign-ins. The password goes straight to Hiro through a pipe and is never saved,
logged or put on a command line. If signing in again fails, your previous sign-in is kept. Don't
retry many times in a row, because Apple may lock the account.

Apple allows only so many devices per account. If signing in says there are no device slots left,
remove an old one with Hiro's `device slots` and `device unbind` commands
(`app/hiro/bin/hiro --help`).

## Files

| In `app/` | What |
|---|---|
| `config.json` | The music folders and your country |
| `settings.json` | Settings of this app |
| `history.json` | The last 1,000 downloads |
| `library.json` | The index of your music folders |
| `checks.json` | Which files were checked for damage, and what was found |
| `downloads.log`, `hiro.log` | Logs of downloads in the current session, and of signing in |
| `hiro/` | Hiro and its Python environment |
| `hiro-state/` | Your sign-in and device |

**Never , EVER share `app/`.** `hiro-state/` contains your sign-in and tokens. **The TUI never sends your credentials anywhere other than Hiro (which sends them to Apple's servers). I am not reponsible for stolen credentials and its your reponsibility where your sensitive credentials are put.**
