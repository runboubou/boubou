# Windows T1 packaging

## Build the complete lab archive

Run [build_archive.py](build_archive.py) from the repository root on Linux
or Windows. Use 64-bit Python 3.11 with pip, network access and the
[Parakeet conversion dependencies](#convert-parakeet). Download the pinned
[Qwen GGUF](#stage-and-check-qwen35-4b) and [Parakeet NeMo](#convert-parakeet)
files first. Choose a new output directory on a volume with room for both
the staged runner and the archive.

```sh
python3.11 -B packaging/qwen/windows/build_archive.py \
  Qwen3.5-4B-Q4_K_M.gguf parakeet-tdt-0.6b-v3.nemo t1
```

The six builders stage `py/`, `llm/`, `model/`, `stt/`, `tts/` and `vad/`.
One rename publishes `t1/runner.tar.gz` and `t1/index.json` together.
For reproducible bytes, use the same staged contents and build toolchain.

Extract the full archive with a tar reader that handles concatenated gzip
members. Python's default `tarfile.open(path)` reads them all. For streaming,
pass a `gzip.open(path, "rb")` stream to `tarfile.open(fileobj=stream, mode="r|")`.
Python 3.11's `r|gz` mode stops after the first member.

The unsigned version 1 index records the T1 profile, archive `size` and
`sha256`, and total `installed_size` in bytes. Each item in `entries` gives
the relative POSIX `path`, installed `size` and `sha256`, and one gzip
member's zero-based byte `offset`, `compressed_size` and `compressed_sha256`.
Each member contains a single regular file with its tar headers and padding.
The final member also contains the two tar end blocks.

## Build and serve transcription only

On a build machine, use 64-bit Python 3.11 and the
[Parakeet conversion dependencies](#convert-parakeet). Download the pinned
[NeMo source](#convert-parakeet) first. The builder checks its SHA-256 and
bootstraps the pinned private Python runtime; choose a new output directory
with enough space for staging and the archive.

```sh
python3.11 -B packaging/qwen/windows/build_transcription_archive.py \
  parakeet-tdt-0.6b-v3.nemo transcription
```

The archive contains only `py/` and `stt/`: the private runtime and the
Parakeet manifest, model and tokenizer. Obtain the exact `index.json` SHA-256
from the trusted build machine. On Windows, extract the archive to a new
local directory with Python's safe data filter, then use that separately
obtained digest:

```powershell
python -c "import tarfile; a=tarfile.open('transcription/runner.tar.gz'); a.extractall('runner-transcription', filter='data'); a.close()"
$pin = Read-Host "Trusted index SHA-256"
.\target\x86_64-pc-windows-msvc\debug\boubou.exe serve pocket-tts:english_2026-10 --apis transcription --headless --local --require-key `
  --runner .\runner-transcription --index .\transcription\index.json --index-sha256 $pin
```

Build the CLI as described below. This installed-only service reads its
already prepared files and does not download at startup; `--offline` is also
accepted. It serves file transcription without speech, Realtime or a phone
page. No public Windows download is claimed.

## Build and serve speech with transcription

On a build machine with the [Parakeet conversion dependencies](#convert-parakeet),
use the locally downloaded pinned NeMo source and a new output directory. The
builder checks the source, bootstraps the pinned private runtime and stages Pocket:

```sh
python3.11 -B packaging/qwen/windows/build_speech_transcription_archive.py \
  parakeet-tdt-0.6b-v3.nemo speech-transcription
```

The archive contains only `py/`, three Pocket `tts/` files and three Parakeet
`stt/` files. Obtain the exact index SHA-256 separately from the trusted build
machine. On Windows, check that digest and the archive digest before extracting
to a new local directory with Python's data filter:

```powershell
$pin = Read-Host "Trusted index SHA-256"
if ((Get-FileHash .\speech-transcription\index.json -Algorithm SHA256).Hash -ne $pin) { throw "Index digest mismatch" }
$index = Get-Content .\speech-transcription\index.json -Raw | ConvertFrom-Json
if ((Get-FileHash .\speech-transcription\runner.tar.gz -Algorithm SHA256).Hash -ne $index.sha256) { throw "Archive digest mismatch" }
python -c "import tarfile; a=tarfile.open('speech-transcription/runner.tar.gz'); a.extractall('runner-speech-transcription', filter='data'); a.close()"
.\target\x86_64-pc-windows-msvc\debug\boubou.exe serve pocket-tts:english_2026-10 --apis "speech,transcription" --headless --local --require-key `
  --runner .\runner-speech-transcription --index .\speech-transcription\index.json --index-sha256 $pin
```

The installed service does not download at startup. After stopping it, the
reverse order also works with `--apis "transcription,speech" --offline` and the
same remaining arguments. Realtime and the phone page are unavailable. Signed
installers and public Windows releases are not covered by this lab archive.

## Verify an installed T1 runner on Windows

From the repository root in PowerShell, use Rust 1.91 or later with the x64
MSVC toolchain. Use a local drive. Put the six unpacked components in
`runner` and keep the index outside it. Get the SHA-256 of the exact
`index.json` bytes separately from the trusted build machine. Computing it
from the copy under test would also trust any changes to that copy.

```powershell
cargo build --locked --target x86_64-pc-windows-msvc --bin boubou
$pin = Read-Host "Trusted index SHA-256"
.\target\x86_64-pc-windows-msvc\debug\boubou.exe verify .\runner .\t1\index.json --index-sha256 $pin
```

The developer command checks the index and every installed file offline.
It prints the verified file count on success and exits nonzero on failure.
It leaves the installation untouched and never starts the runner. Catalog
trust, setup and repair are separate from this lab check.

### Talk to the installed runner

With an NVIDIA GPU, start a conversation from the same arguments:

```powershell
.\target\x86_64-pc-windows-msvc\debug\boubou.exe run .\runner .\t1\index.json --index-sha256 $pin
```

The first run hashes every installed file again and leaves a file named
`checked` in the runner folder. Later runs compare only the names, sizes and
times of the files, so they start much sooner. After one of these changes,
`boubou verify` finds a mismatch, or a runner fails to start or stops
unexpectedly, the next run hashes everything again. The desktop app does the
same. Delete `checked` to force it.

The command then starts the runner and waits up to five minutes for its
models. Type a line and press Enter. The reply text
appears as it is spoken, and lines typed during a reply wait their turn.
Replies [follow the default sound output](#when-the-sound-output-changes). If it
cannot open, the command says so and shows replies as text only.

To speak, hold Right Ctrl while the console window has focus and release it
when done. Pressing it stops the current reply. Recording ends by itself
after 30 seconds. The default microphone must run at 16000, 44100, 48000 or
96000 Hz. It opens once the runner is ready and stays open until the command
ends. Audio is sent only for a held key. If the microphone cannot open, the
command says so and takes typed lines only. It also says when the Windows
privacy settings deny desktop apps the microphone, but still tries to open it.
In Windows Terminal, the key also works while another tab of the same window is
selected. Shortcuts with Right Ctrl count as talking, so use the left one for
those.

If a hold of half a second or longer sends nothing, or no words are recognized in
it, the command says so in one line. A shorter press stays silent. So does a hold
that a newer press replaces, or whose key can no longer be read within its first
half second, as when you switch to another window.

A game can take the conversation over through its [mailbox](../../../docs/link.md).
The command watches the usual game folders and the
[shared folder](../../../docs/link.md#the-shared-folder), where any app can make its
own. `--game-folder <FOLDER>` adds a folder that holds an app's mailbox, or a
game's data folder. Repeat it for more.
Start the game before or after the command. A game that says hello while the
runner loads is told to wait, then links without loading its save again.
When a game links, the current reply or recording stops. Until the game leaves,
only the game talks. Hold Right Ctrl in the console window to speak to it. The
key does nothing while the game's window has focus. Lines typed in the console
wait, as does Ctrl+Z. If the microphone stops, the command says so, and the game
still takes typed turns. Restart the command to speak again. If the game goes silent for five
seconds, for example while it loads a save, the waiting lines go to the private
conversation, and an earlier Ctrl+Z then ends the run. A second BouBou for the
same user runs without a game link.

Press left Ctrl+Z, then Enter, to finish the current reply and stop the runner.
Ctrl+C or closing the window drops the current reply, stops the runner and
removes its `%TEMP%\boubou-*` work directory. That can take a few seconds. A
second Ctrl+C ends everything at once and may leave the directory behind. So
may signing out, shutting down, or a window that Windows closes before the
runner has stopped.

### Prepare the runner in the desktop app

A desktop build that knows where the runner is prepares it by itself on an
ordinary launch, also when it starts with Windows. Set all four variables when
building, or none:

| Variable | Value |
| --- | --- |
| `BOUBOU_WINDOWS_RUNNER_ARCHIVE_URL` | Address of `runner.tar.gz`, on a server that supports byte ranges |
| `BOUBOU_WINDOWS_RUNNER_INDEX_URL` | Address of its `index.json` |
| `BOUBOU_WINDOWS_RUNNER_INDEX_SIZE` | Size of `index.json` in bytes |
| `BOUBOU_WINDOWS_RUNNER_INDEX_SHA256` | SHA-256 of `index.json`, in lower case |

A wrong value fails the build. Both addresses must use HTTPS, except in a debug
build. Without the variables, an ordinary launch prepares nothing and answers no
game.

[windows-installer.yml](../../../.github/workflows/windows-installer.yml) signs and
packs the runner first, and then builds the app for exactly that runner at
`https://dl.runboubou.com/windows/<version>/`. To publish a version, upload
`BouBou-Setup.exe`, `runner.tar.gz` and `index.json` of one run there, and never
change them: an app refuses the runner of another run. The archive is over 5 GiB, so
Cloudflare R2 needs a multipart upload.

The app checks the PC first and requests nothing if BouBou cannot run on it. Its
menu then says **Standby**, and it downloads nothing until a game says hello and
sends a status. From then on, also after a restart, it downloads what is missing
to `%LOCALAPPDATA%\BouBou\runner` and, after a download, tries one reply without
a microphone or sound. It leaves out `stt/`, about 2.5 GB unpacked, because it
offers no held speech. Games that say hello meanwhile are told to wait and link
afterwards. The app shows no notification. Its menu says **Checking**,
**Preparing** with the size of the download, **Testing** or **Ready**, and offers
**Pause** and **Resume**. A pause lasts until **Resume**, also after a restart.
If something fails, the menu says why and offers **Try again**, or **Repair** for
damaged files. Each launch checks the files and replaces damaged ones.

The app keeps a log of at most 768 KiB in `%LOCALAPPDATA%\BouBou\logs`: versions,
steps, error codes, the runner's exit status, where a panic happened and how long
replies took. It has no speech, text, app names or paths, and BouBou uploads
nothing.

Until the runner is ready, a small window shows the same with a progress bar, the
graphics card, also one that BouBou cannot run on, and **Start with Windows**. It
opens when a person starts the app, but not when Windows or a silent Setup does,
which pass `--background`. **Run in background**, Esc and closing hide it, and
the setup goes on. Start the app again or choose **Show setup** in the menu to
bring it back. It closes by itself once BouBou is ready. From then on that row is
**Show status**, with the connected app beside it, and the window has the full name.

An ordinary launch offers typing and spoken replies, but
[no voice](#answer-games-from-the-desktop-app).

### Uninstall the desktop app

Quit the game, then open Windows Settings > Apps > Installed apps > BouBou and
choose **Uninstall**. BouBou says how large the downloaded models are and asks
whether to keep them. **Cancel** changes nothing. While a game uses BouBou, it
refuses to uninstall.

The app, its settings, logs, reports, caches and unfinished downloads are removed.
Kept models stay in `%LOCALAPPDATA%\BouBou` with their notices, also those of an
installation that did not finish. A new installation checks them and downloads only
what is missing. Your games, saves, personal voices, `~/.boubou/apps` and files that
BouBou did not make are never touched. If you turned BouBou off in Windows Startup
apps, Windows remembers that.

A script can uninstall without a window. It keeps the models unless told otherwise:

```powershell
& "$env:LOCALAPPDATA\BouBouApp\current\boubou-desktop.exe" --uninstall --silent --remove-models | Out-Host
```

| Option | Effect |
| --- | --- |
| `--silent` | Asks nothing. Keeps the models. |
| `--keep-models` | Keeps the models without asking. |
| `--remove-models` | Deletes the models without asking. |

| Exit code | Meaning |
| --- | --- |
| 0 | Uninstalled. |
| 1 | A game uses BouBou. Nothing was changed. |
| 2 | BouBou is busy or not installed there, or an option is wrong. Nothing was changed. |
| 3 | Uninstalled, but some files could not be deleted, usually because they are in use. `--silent` prints their paths. |
| 4 | The data is removed, but not the program. |
| 5 | You chose **Cancel**. Nothing was changed. |

The program itself goes a few seconds after the command ends. If `boubou run`
answers games meanwhile, reports and the graphics driver's cache stay, because
both copies share them, and the exit code is 3. If `%LOCALAPPDATA%\BouBou` is a
link to another folder, nothing in it is deleted. `Update.exe --uninstall` is not
for direct use: it removes the program and leaves all data.

### Answer games from the desktop app

The desktop app can answer games with a runner that you installed by hand:

```powershell
.\target\x86_64-pc-windows-msvc\debug\boubou-desktop.exe --runner .\runner --index .\t1\index.json --index-sha256 $pin
```

This manually configured developer launch stays in the notification area and
starts the runner, out of sight, when a game says hello. The game is told to
wait while the runner loads, then links. Replies play on the
[default output](#when-the-sound-output-changes).
The app watches the same folders as `boubou run`, with the
[shared folder](../../../docs/link.md#the-shared-folder), and `--game-folder <FOLDER>`
adds one here too. It answers one app at a time. Another one is told that BouBou
is in use, and links after the first has left. These arguments win over a runner
that the build can [prepare itself](#prepare-the-runner-in-the-desktop-app).

Open the app's menu to see how far a game is. It says **Preparing** while the
runner loads and the game links, then **Connected** until the game leaves, even
while the game is paused. Below that, it names a game that BouBou knows, such as
Project Zomboid, or shows the ID of an app in the shared folder. It cuts a long
ID short. An open menu does not update itself.

When a game goes silent for five seconds, the app ends its conversation and
closes the microphone. If the app saw the game's program run and it has ended,
two seconds are enough. If the game's program still runs, for example at its main
menu, the runner stays loaded for up to two minutes, so the next save links
without loading it again. Meanwhile the menu says **Preparing**. The app stops
the runner when the program ends, another game needs it or the time is up. A
save that is back in time keeps the runner, even while it stays paused, and plays
on the sound output that is the default by then. This works only for games that
BouBou knows and for apps with an [approved program](#let-an-app-in-the-shared-folder-use-voice).
A game started through `java.exe` is not recognized, and its runner stops with
the conversation.

Type in the game, or hold Right Ctrl there to speak and release it when done.
The 30-second limit, the sample rates and the note on shortcuts above apply
here too. Voice requires a mod that supports [talk-key reports](../../../docs/link.md#report-the-talk-key)
and the app's own program in front. For Project Zomboid that is
`ProjectZomboid64.exe`. An app in the shared folder needs an
[approved program](#let-an-app-in-the-shared-folder-use-voice). BouBou offers voice
once that program has been in front. Started from a `.bat` file, Project Zomboid
runs as `java.exe`, which could be any Java program. You can type there, but the
key does nothing and the game is not told that voice works.

The microphone opens after a press is confirmed. It then stays open between
holds while you play, and Windows shows its microphone icon. An unconfirmed
press leaves the current reply alone and closes a warm microphone. Press again
after returning to the game. The microphone closes, and BouBou drops what you
were saying, when any of these happens:

- You switch to another window, lock the PC or pause the game.
- You clear the switch for an app's voice in the menu.
- You load another save, or the game has sent BouBou nothing for two seconds.
- The runner or the microphone stops.
- Windows changes the default microphone.
- Windows no longer lets BouBou read the key.
- You quit BouBou.

BouBou can take a second to notice that you paused, or that you play again. Hold
the key only after that. A cold microphone takes a moment to open after
confirmation, so the first syllable can be lost.

A confirmed press cannot prove continuous keyboard ownership. Steam can open
and close entirely within one hold without BouBou noticing. This developer
launch can still record and send that hold, so only it offers voice. An ordinary
launch must not: it reads no key, opens no microphone and shows nothing about
voice in its menu. Typing, captions and spoken replies do not need it.

When a hold ends, its audio goes to the runner on this PC. All other sound
passes through a two-second buffer in memory and is dropped. BouBou saves no
recording. The recognized words go to the game, and into a
[report](../../../docs/link.md#local-reports) if you ask for one.

Typing always works. BouBou turns voice off and tells the game in these cases:

- Windows denies the microphone.
- BouBou finds no working microphone when you press the key.
- The microphone stops, and there is no other one to use.
- Windows does not let BouBou read the key.

While the game is connected, the app's menu says why and what to do. BouBou
looks for a microphone once a second without opening it. When there is one, the
game offers voice again in the same save. If Windows changes the default
microphone while you speak, BouBou drops what you said. Hold the key again to
use the new one.

If Windows may be blocking the microphone, **Open Microphone settings** opens
Settings > Privacy & security > Microphone. If it was blocked when the game
connected, restart the game to speak.

A game can ask for [action assistance](../../../docs/link.md#optional-decision-model).
After the first request from a game that is not paused, the app downloads about
600 MB in the background. The game can chat meanwhile and gets assistance when
the files are verified and loaded. While they load, for up to ten seconds,
Right Ctrl does nothing. They stay in
`%LOCALAPPDATA%\BouBou\decision`, so later sessions need no download.

On a card older than RTX 30, the graphics driver compiles the model's GPU code
at the first start. That can take a few minutes. BouBou keeps the result in
`%LOCALAPPDATA%\BouBou\cuda-cache`. The driver compiles again after a driver
update.

While the game is connected, the app's menu shows how far the download is. If
it or a later step fails, the menu says why, and **Try again** there repeats
it. The next conversation also tries once more. To stop it or
to turn assistance off, clear **Action assistance** in the app's menu. BouBou
remembers that and keeps the files.

Only one BouBou per user answers games. A second launch of the app shows the
first. If `boubou run` already answers games when the app starts, the app
starts no runner. To take over, quit `boubou run`, then choose **Try again** in
the app's menu. A `boubou run` started after the app loads a second runner that
answers no game.

If a game gets no answer, open the menu. It says why and what to do. **Try
again** starts over without restarting the app and repeats nothing from before.
A running game links again by itself. Wrong options need a new launch, and so
does a wrong path or digest. The menu usually shows those as runner files that
it could not verify. `boubou run` with the same arguments shows the details.
Quit stops the runner, which can take a few seconds after the icon goes. Start
with Windows starts the app without these arguments.

### When the sound output changes

Replies in the app and in `boubou run` play on the Windows default sound output.
You can plug in or remove a headset, or choose another default, during a game or a
conversation. The game stays linked, and typing, captions and voice go on.

- A reply that was playing stops for good. Its text still arrives in full, and
  BouBou tells the model how much of the reply was heard. A game that asks for
  [delivery receipts](../../../docs/link.md#decision-turns) gets `interrupted`.
- The next reply plays on the new default output.
- Without any output, replies show as text only, and BouBou looks for one every two
  seconds. A reply that began as text stays text. The next one plays.

While there is no output, the app's menu says so for a connected game, and
`boubou run` prints a line when the output goes and when there is one again.

### Let an app in the shared folder use voice

In the developer launch, BouBou's menu has a switch for a connected app that asks
for voice, such as **Voice in com.example.reader…**. Choose it, then choose the
program that the app runs in. BouBou suggests none. Bring that program to the front,
and the app can use voice in the same conversation. The choice belongs to that app
ID and that path. BouBou remembers it for your Windows user, under
`HKCU\Software\BouBou\VoicePrograms`. If you move the program, choose it
again, after clearing the switch if it is still on.

Clear the switch to take voice back. BouBou drops what you were saying and closes
the microphone, and only then shows the switch as off. The switch itself opens no
microphone and changes no Windows setting.

You can also say it when you start BouBou, by app ID. Repeat the option for more
apps. It applies to this launch only, needs `--runner` and wins over the choice in
the menu, which shows the switch as on and does not let you change it:

```powershell
.\target\x86_64-pc-windows-msvc\debug\boubou-desktop.exe --runner .\runner --index .\t1\index.json --index-sha256 $pin --voice-program "com.example.reader=C:\Program Files\Reader\Reader.exe"
```

Voice then works in that program and no other, not even one with the same file
name in another folder. BouBou compares real paths, with links resolved, and
ignores case. A program whose path Windows does not let BouBou read or resolve
does not count. Without an approval, an app in the shared folder can only type.

BouBou accepts a program only if all of these hold:

- It is an absolute path to an existing `.exe` file.
- The program is not in the Windows folder.
- It is not a shared runtime, which could be any app: `java.exe`, `javaw.exe`,
  `python.exe`, `pythonw.exe`, `node.exe` or `dotnet.exe`.

The last two rules look at the file that a link leads to. If your choice in the
menu breaks a rule, BouBou says which one and changes nothing.

In `--voice-program`, the part before the first `=` must also be an
[app ID](../../../docs/link.md#the-shared-folder), and no other `--voice-program`
may have the same one. If one option breaks a rule, no runner starts and the menu
says **BouBou cannot use a program given for voice**. The same happens if a path
with spaces has no quotes. Correct it and start the app again.

### Optional action decisions

Native tools require only the six base components. For a host that also
offers [decision assistance](https://github.com/runboubou/boubou/issues/305),
stage the files from [the pinned revision](../decision-model.json) of
[the decision model](https://huggingface.co/runboubou/action-decider-149m)
in a separate directory. Include the notices and no cache metadata.
The check skips `desktop.ini` and `Thumbs.db` there, which Explorer may add.
Any other extra file fails it.
A runner built before R3-S3 refuses these files when a session enables
assistance, so rebuild it first.
To verify both installations offline, add the directory to the check.

```powershell
.\target\x86_64-pc-windows-msvc\debug\boubou.exe verify .\runner .\t1\index.json --index-sha256 $pin --decision-model .\decision
```

The desktop app selects the directory with `Owner::with_decision_model`.
Standalone launches verify it before starting. A Link launch can reserve an
empty local directory and start chatting while the desktop prepares the files.
Only the host chooses that path. It never comes from a Link message.

After a live request, run the job returned by `Owner::prepare_decision` on
the setup worker. Offline mode only verifies. Online, the job fetches missing
or damaged files from the pinned revision. Progress counts received bytes
among the files needing repair, including what an earlier job left behind. A
connection that sends nothing for 30 seconds counts as lost. Each job repeats
lost or refused requests up to five times, after 2 to 32 seconds. The sibling
`.download` directory holds resumable parts and quarantined copies outside the
installed package.

After success, send the [enable update](../../../docs/link.md#optional-decision-model)
at idle. The check permits one update on this connection. Wait for confirmation
before offering actions. Call `cancel_decision_check` on withdrawal. For
another client or save, `Owner::reconnect` starts a fresh session on the loaded
runner and cancels the check itself. A failed check leaves the conversation
running.

### Test runner ownership and Realtime without models

Run these checks from the repository root with Windows x64 Python 3.11
and the MSVC toolchain. The driver uses pip to download the hash-pinned
`websockets` wheel from [the Windows lock](requirements.lock) for the
isolated fixture. The tests need no GPU, speech packages or model files.

```powershell
cargo test --locked --target x86_64-pc-windows-msvc --bin boubou
python -B .github/scripts/check_windows_runner.py
```

The [driver](../../../.github/scripts/check_windows_runner.py) builds the
Rust test executable, or accepts its path as the only argument. It stages
the [real entry point](boubou_runner.py) with a stand-in service and a
descendant holding a second port. It checks ordinary shutdown, startup
failure and cancellation, forced cleanup, and runner and host crashes.
The Realtime cases check 24 kHz session setup, delayed listening, a typed
reply, and retirement after a refusal, missing or incorrect acknowledgement,
cancellation, runner exit or a stopped model. One case links a game that says hello
through a real mailbox folder before the session opens. One case replaces the session on a loaded runner that is briefly busy. In another, the runner stays busy until the host gives up.
The same host starts a fresh session after each failure. The unrelated control process must survive every case.

The verified owner creates a fresh DXGI inventory before each runner launch.
It skips cards older than RTX 20 (compute capability 7.5), which the model
server has no code for. `nvcuda.dll` names the capability. A card that it does
not list is chosen only when no listed card can run T1.
It chooses NVIDIA hardware by exact dedicated video memory bytes, breaking
ties by the smaller unsigned LUID. It requires a complete, current inventory
and confirms exactly one physical adapter per candidate through
[the Windows physical adapter count query](https://learn.microsoft.com/en-us/windows-hardware/drivers/ddi/d3dkmthk/ne-d3dkmthk-_kmtqueryadapterinfotype).
The selected LUID and node zero go through the private handoff. Startup
stops on an invalid candidate, a linked adapter, or a stale inventory.
The desktop app also requires Windows 11 (build 22000) on an x64 PC, and 7,680 MiB
of video memory and driver 616.92 on the chosen card. Its menu says which one is
missing. `boubou run` does not require them. The app checks the PC before it
reads any runner file, and again at the launch.

Debug builds skip the search for a card when `BOUBOU_TEST_CARD` names a file with
the driver version of a stand-in card, such as `61692`. The
[desktop check](../../../.github/scripts/check_windows_desktop.py)
uses that to start a [stand-in service](../../../.github/scripts/stand_in_realtime.py)
without an NVIDIA card. Debug builds also take the shared folder from
`BOUBOU_TEST_APPS` if it is set, so the check uses one of its own. With
`BOUBOU_TEST_PROGRAM` set, they open no file dialog for voice, and wait for that
file to name the program instead.

The ordinary tests exercise native enumeration without an NVIDIA requirement.
The driver checks two synthetic inventories through the real handoff and
verifies that failed selection leaves the host ready for a fresh launch.
Use the physical test below to qualify an actual selection and model startup.

## Review the unpacked runner offline

Use host Python 3.11 and the checkout that built the runner. With
`--downloads downloads`, [build_runtime.py](build_runtime.py) keeps the
locked wheels in `downloads/wheels` and its four archives in
`downloads/sources`. Point `runner` at the directory containing all six
unpacked components. Choose a new output directory outside all three inputs.
Our signatures change files, so run this before signing.

```sh
python3.11 -B packaging/qwen/windows/build_inventory.py downloads/wheels downloads/sources runner review
```

`review/inventory.json` lists each installed file once in `entries`.
Compare its `path`, `size` and `sha256` with the archive index. Each
`owner` names a key in `components` or a wheel in `wheels.distributions`.
`py/deps.zip` lists member counts by wheel. The full wheel report under
`wheels` retains paths relative to `py/` and individual ZIP member names.
`native_files` lists installed DLLs, EXEs and PYDs across the runner.

Follow `license_files` and `notice_candidates` to the original bytes in
`review/texts/<sha256>`. Check `without_license_file` for components with
no supplied license file and `wheels.without_license_file` for missing
`License-File` declarations. Both lists include gaps even when candidates
exist. Review of embedded libraries and redistribution rights remains pending.

### Release check for license texts

[licenses.json](licenses.json) is the reviewed list of gaps. It names a
component, a wheel or an installed file, the SHA-256 that was reviewed, and one
or more of these:

- `supplied`: texts that the wheel holds without declaring them.
- `texts`: upstream texts to download, each with its source and SHA-256.
- `crates`: the Rust crates in a wheel without an SBOM, by name and version. Their
  SHA-256 come from the pinned `Cargo.lock`.
- `missing`: why a text is not available, or what the distribution review has not
  confirmed yet. The release stays blocked.

```sh
python3.11 -B packaging/qwen/windows/build_licenses.py collect review runner/py/licenses
python3.11 -B packaging/qwen/windows/build_licenses.py resolved packaging/qwen/windows/licenses.json
```

The first command copies the texts from the inventory and from the list,
unchanged, into a folder for each component. `components.json` there gives their
sources. It fails on a gap that is not on the list, on an entry for other bytes and
on a text that changed upstream. The second fails while any entry has `missing`.

The SBOM in a wheel's `dist-info/sboms` names its Rust crates with their SHA-256.
The first command downloads each crate from crates.io, about 80 MB in all, and
takes the license texts from it. A crate without a text in its root needs an entry
like `alloc-stdlib-0.2.2.crate`. So does a crate that leaves one of its texts out, like
`brotli-8.0.1.crate`, but the check does not find that. An SBOM also
names crates that are only for other systems or for the build.

In [windows-installer.yml](../../../.github/workflows/windows-installer.yml), the
job that packs the runner runs the inventory and `collect` on the complete unsigned
runner. The last job runs `resolved`. On a pull request,
[qwen-windows.yml](../../../.github/workflows/qwen-windows.yml) checks only the
Python packages and their crates. To add an entry, read the terms at the source of the exact pinned
version. An entry is not an approval to redistribute. The check does not find
libraries linked into a file, so look for them when a pin changes. For Rust code
without an SBOM, list the crates at the commit that built it, and compare them with
the crate paths in the file:

```sh
cargo tree --locked -e normal --target x86_64-pc-windows-msvc --prefix none --features python
```

Velopack's programs use `-p velopack_bins --features windows` and the target
`x86_64-win7-windows-msvc`. Neither an SBOM nor `cargo tree` names Rust's standard
library, which is in these files too. Each wheel with Rust code therefore needs
`COPYRIGHT-library.html` from the `rustc` package of the version that built it. Look up
the commit in the `rustc` paths in its library. orjson's library has no such path, so
its version comes from the release workflow at its tag. `collect` downloads about 600 MB
for these eight texts. `check` does not download them.

The app package has its own texts, for the Rust crates, the Rust standard library,
and Velopack with the crates in it. [licenses.py](../../../desktop/packaging/windows/licenses.py) collects
them with the [list](../../../desktop/packaging/windows/licenses.json) for a crate
without a text. The Setup checks on a pull request and the release both refuse a
package with other members or bytes than these. `resolved` reads this list too.

[LICENSE-windows.txt](../../../desktop/packaging/windows/LICENSE-windows.txt) in the app
package holds what users accept for the files of Microsoft, Intel and NVIDIA. Link it
wherever people download BouBou for Windows, and update it when such a file is added.

**Licenses** in the BouBou menu opens the folder beside the app, and `py/licenses`
of the runner once it is installed.

## Stage and check the CUDA server

Run [build_llama.py](build_llama.py) with Python 3.11 and network access on
Windows or Linux. Use a new directory separate from the speech runtime.
The builder pins the [llama.cpp b11960](https://github.com/ggml-org/llama.cpp/releases/tag/b11960)
Windows x64 CUDA 13.4 archives and stages only the server, its libraries and
the llama.cpp and LLVM OpenMP notices. It checks every file before publishing.

On Windows, run these commands from the repository root in PowerShell.

```powershell
$win = "packaging/qwen/windows"
$server = "$env:TEMP\Moved server"
python -B "$win/build_llama.py" "$env:TEMP\llama"
Move-Item "$env:TEMP\llama" $server
python -X utf8 -B "$win/check_llama.py" $server
```

This [check](check_llama.py) needs no weights or CUDA toolkit. It verifies
the files again, starts the server with an empty PATH, checks its version
and backend paths, and loads all three NVIDIA DLLs. Without a selection,
the check can pass on a CPU-only machine.

Use the verified directory as the server's working directory and omit
`GGML_BACKEND_PATH` from its environment. This build searches both the
executable directory and the working directory for backends.

### Check a selected GPU in the lab

Start with `CUDA_VISIBLE_DEVICES` unset so the driver can enumerate all
cards. Set `$adapterLuid` to the selected [DXGI adapter's AdapterLuid](https://learn.microsoft.com/en-us/windows/win32/api/dxgi/ns-dxgi-dxgi_adapter_desc1)
from this boot and `$nodeIndex` to its zero-based node index (0 for a single node).
Format the LUID as 16 hex digits, eight each for HighPart and LowPart.

```powershell
$luid = "{0:X8}{1:X8}" -f $adapterLuid.HighPart, $adapterLuid.LowPart
python -X utf8 -B "$win/check_llama.py" $server --luid $luid --node $nodeIndex
```

[`cuda_uuid(luid, node)`](cuda_device.py) takes the unsigned 64-bit LUID
and node index. It matches both through the Windows CUDA driver and returns
the full [GPU UUID](https://docs.nvidia.com/cuda/cuda-programming-guide/05-appendices/environment-variables.html#cuda-visible-devices).
Only the server child receives that UUID in `CUDA_VISIBLE_DEVICES`.
Expect exactly one visible device, `CUDA0`. Keep identifiers out of reports.
[Check actual placement](#check-t1-placement-on-windows) after staging the model.

On a Windows 11 NVIDIA PC, inspect the current DXGI inventory independently,
including adapters without display outputs. Disconnect from the network and
run the owner against a relocated, complete T1 installation. Obtain the
index digest from the trusted build machine as for the offline check above.

```powershell
$env:BOUBOU_TEST_T1_ROOT = (Resolve-Path .\runner).Path
$env:BOUBOU_TEST_T1_INDEX = (Resolve-Path .\t1\index.json).Path
$env:BOUBOU_TEST_T1_PIN = Read-Host "Trusted index SHA-256"
cargo test --locked --target x86_64-pc-windows-msvc --bin boubou -- --ignored --exact windows::runner::tests::selected_gpu_realtime
```

The test uses the normal owner to select, start, connect to the authenticated
Realtime session and shut down. Inspect `Endpoint::handoff` locally in a
debugger to compare the chosen identity with the largest eligible card.
Confirm actual CUDA placement on that card and check that the runner,
server, and listeners exit. Repeat with a different enumeration order,
a hybrid laptop, and two NVIDIA cards where available. Remove or disable
the selected device during startup and check that startup fails without
switching cards. Keep adapter and CUDA identifiers out of reports.
Memory admission and [process-tree memory measurements](https://github.com/runboubou/boubou/issues/192)
are separate from this selection check.

## Stage and check Qwen3.5-4B

Save [Qwen3.5-4B-Q4_K_M.gguf](https://huggingface.co/unsloth/Qwen3.5-4B-GGUF/resolve/e87f176479d0855a907a41277aca2f8ee7a09523/Qwen3.5-4B-Q4_K_M.gguf)
as a regular file. Run [build_qwen.py](build_qwen.py) with Python 3.11 on
Windows or Linux. Use a new directory outside the server directory. The
builder checks the staged copy against the [pinned size and SHA-256](qwen.py)
before publishing it as `qwen.gguf`. Linux builds require `renameat2` with
`RENAME_NOREPLACE` to preserve a directory created by another process.

```powershell
$win = "packaging/qwen/windows"
$source = "$env:USERPROFILE\Downloads\Qwen3.5-4B-Q4_K_M.gguf"
$model = "$env:TEMP\Moved model"
python -B "$win/build_qwen.py" $source "$env:TEMP\model"
Move-Item "$env:TEMP\model" $model
python -X utf8 -B "$win/qwen.py" $model
```

Call `qwen.verify(model_dir)` before starting the server. It checks the
installed bytes offline and returns the absolute path for `--model`.
The command above prints that path only on success.

### Check T1 placement on Windows

On a Windows 11 NVIDIA PC, disconnect from the network and reuse the
relocated directories and adapter selection above.

```powershell
python -X utf8 -B "$win/check_llama.py" $server --model $model --luid $luid --node $nodeIndex
```

Expect full offload and authenticated access, then confirm the child and
its listener are gone. Repeat with an absent node and expect failure.
The [launcher](launch_llama.py) checks that the device named during CUDA
initialization matches the one used for loading. Expect 33/33 layers and
two model buffers. The CPU maps the 497.31 MiB input embedding. CUDA0
holds at least 2,603.50 MiB, including a copy of that embedding for output.
Confirm these sizes on the physical card before qualification.

## Stage and check the private Python

Run the [builder](build_runtime.py) with Python 3.11, pip and network
access on Windows or Linux. Use new output paths. It verifies the
interpreter, [Windows wheels](requirements.lock), Microsoft redistributable
and NLTK archive before unpacking them. It publishes the runtime
in one rename. Neither the build nor these checks need speech model weights.

The interpreter imports packages listed in `ZIP_PACKAGES` from `deps.zip`
beside `python.exe`. Update `DEPS_SHA256` when changing the packed wheels.
The builder and the check below verify this digest. Native modules, wheel
metadata and notices stay loose. Transformers, NLTK, SymPy and NetworkX
need filesystem paths for source or data. Keep pytz loose too because
it opens each zone file when building its list of time zones.

The builder leaves out PyTorch's C++ headers, except those in
`NOTICE_HEADERS`. They hold licenses or copyright lines for code in its DLLs
that its `LICENSE` and `NOTICE` omit. Check the list again when updating PyTorch.
It also leaves out the `tests` folders of loose packages.

On Windows, run these checks in PowerShell from the repository root.

```powershell
$win = "packaging/qwen/windows"
$runtime = "$env:TEMP\Moved speech"
$graph = "$env:TEMP\mul_1.onnx"
python -B "$win/build_runtime.py" "$env:TEMP\stage" --test-model $graph
Move-Item "$env:TEMP\stage" $runtime
& "$runtime\python.exe" -I -B "$win/check_runtime.py" $graph
& "$runtime\python.exe" -I -B -m unittest discover -s $win
```

The check verifies loaded DLL paths and runs two offline CPU calculations
with a 130-byte example from the locked ONNX Runtime wheel. Omit
`--test-model` when building for distribution. The graph stays outside the runtime.

For standalone checks, call `boubou_speech.prepare()` in the private interpreter
before importing Pocket or the speech handlers. The application below calls
it for you. It verifies the DLLs and NLTK data, limits
NLTK to that directory, imports and returns the pipeline, and keeps the
compiler cache outside the installation. Missing or damaged data stops
startup even when the user has another copy.

### Review the Windows wheels offline

Keep the [locked wheels](requirements.lock) in a separate directory. To
fetch them on a connected build machine, use the same selection as the
[runtime builder](build_runtime.py).

```sh
python3.11 -I -m pip --isolated --disable-pip-version-check download \
  --platform win_amd64 --python-version 3.11 --implementation cp --abi cp311 \
  --only-binary=:all: --require-hashes --no-deps -r packaging/qwen/windows/requirements.lock -d wheels
```

Run the [inventory builder](build_wheel_inventory.py) offline with host
Python 3.11 from the checkout that staged `py/`. Choose a new output
directory outside both inputs.

```sh
python3.11 -B packaging/qwen/windows/build_wheel_inventory.py wheels py review
```

`review/inventory.json` maps each verified wheel to its installed files
relative to `py/`. A `deps.zip` entry names its `member`. The report lists
omissions, the scikit-learn edit, shipped DLLs, PYDs and EXEs, and BouBou
helpers separately. Follow each `license_files` or `notice_candidates`
digest to the original bytes in `review/texts/<sha256>`. Filename matches
are only candidates. Check `without_license_file` for packages with no
declared text and their native file counts.

Review stays pending. The inventory grants no redistribution approval.
For the interpreter and other assets, [review the unpacked runner](#review-the-unpacked-runner-offline).

### Run the private Realtime service

Install the private Python in `py/`. Put the server in `llm/`, Qwen in
`model/`, Parakeet in `stt/`, Pocket in `tts/` and both detectors in `vad/`
beside `py/`. The [runner](boubou_runner.py) finds them from its executable.
The Windows host owns process creation and job assignment.

1. Set `SO_EXCLUSIVEADDRUSE` on an IPv4 TCP socket before binding it to
   `127.0.0.1:0`. Keep the assigned port. Leave the socket unconnected
   and do not call `listen()`.
2. Create an anonymous pipe and a private kill-on-close job. Start
   `py\pythonw.exe -I -B -m boubou_runner HANDLE` by absolute path with
   `CREATE_NO_WINDOW` and `CREATE_SUSPENDED`. Set `STARTF_USESTDHANDLES`
   and three null standard handles. Pass only the inheritable read handle
   in `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` and its decimal value for `HANDLE`.
   Assign the job at creation with `PROC_THREAD_ATTRIBUTE_JOB_LIST`.
3. Close the host's read end. The [Rust owner](../../../src/modular/windows/runner.rs)
   confirms job membership before resuming the interpreter. If assignment
   fails, close the pipe and socket and end the child. Otherwise call
   `WSADuplicateSocketW` for the child PID, close the original socket and
   write one 739-byte record. The runner allows ten seconds for the whole
   record. Keep both keys out of arguments, environment and logs.

Use little-endian fields without padding (`<4sQBH64s32s628s`).

| Byte offset | Field |
|---|---|
| 0 | Four ASCII bytes `BBR1` |
| 4 | Nonzero unsigned 64-bit DXGI adapter LUID |
| 12 | One-byte node index, 0–31 |
| 13 | Assigned port as an unsigned 16-bit integer |
| 15 | Runner key, 64 lowercase ASCII hex digits |
| 79 | Link key, 32 lowercase ASCII hex digits or 32 NUL bytes if absent |
| 111 | The 628-byte Windows x64 `WSAPROTOCOL_INFOW` duplicate |

Keep the write end open without sending more data. Closing it signals
stop, including during startup. The runner calls [`serve`](boubou_realtime.py)
once with the reserved socket. It exits with status 0 on owner stop, 71 if
the model process ended by itself, or 1 on an invalid or truncated handoff,
extra data or any other service failure.

The listener opens after [model startup](launch_llama.py), one `qwen` warmup,
all six workers and ASGI startup. Connect to `/v1/realtime` over WebSocket
with exactly one `Boubou-Runner-Key` header. The service admits one session
at a time and rejects HTTP requests, including WebRTC offers.

`serve()` returns on owner stop. An invalid socket raises `ValueError`.
Startup failure, an unexpected pipeline stop or a worker or model exit
raises `RuntimeError`, as `ModelStopped` if the model process ended by itself.
The service closes the listener and connections,
joins the workers, then leaves `application()`, which closes the model
client before reaping the server. If cleanup stalls for ten seconds,
the runner exits with the same status, 71 or 1. Never replay a turn after failure.

The builder copies [voice.py](../voice.py) unchanged as `boubou_voice.py`.
Its hooks apply to the whole process. The context suppresses Python logs
and conversation output to keep replies private. Send `boubou.input_audio_boundary`
at the end of held input. The microphone and recognition run at 16 kHz mono,
and speech stays at 24 kHz. Request 24 kHz playback in `session.update`.
Without a rate, Realtime converts the speech to 16 kHz.

The [Responses handler](boubou_responses.py) streams
subsequent calls to the same IPv4 loopback `/v1/responses` endpoint without
proxies, redirects or retries. Keep the launch key in memory and separate
from the voice credentials.

The handler sends the `max_output_tokens` of the response, otherwise of the
session, unchanged to the model. Without either, a reply gets 256 tokens when
tools are available, 1,024 for tool-free text with `conversation="none"`
(a Link `ask`) and 128 otherwise. An empty `tools` list or
`tool_choice="none"` disables tools. `"inf"` lets the reply use the rest of
the 8,192-token context, or of a smaller Link context budget. Link refuses a
request that does not fit together with this limit, or with the default for
`"inf"`. A required or named function, or one that the decision model chose,
follows the [same rules](../../../API.md#realtime-context-limit) with a default
of 256 tokens.

T1 speaks a whole reply, split into sentences like on macOS and Linux. Each
one is spoken as soon as it is complete. Captions and history match the spoken
text. A reply that reaches its token limit speaks the whole sentences so far,
leaves out the unfinished one and ends as `incomplete`. It also leaves out a
last sentence like “It costs $3.”, because the number could go on. For short
replies, ask for them in the instructions. The default of 128 tokens can be
longer than two sentences.

The handler checks the full response, counts all tokens and keeps tool
arguments intact. `boubou.link.speak` reads the supplied line verbatim.
Text-only replies, including `ask`, stream unchanged. Wait for successful
completion before using an isolated answer.

The handler requires a positive integer output count and treats a count
at or above the token limit, or a full context, as `incomplete`, even if the
server reports success. A failed or incomplete turn commits no reply to history
and discards pending calls. An interrupted one also discards them, but history
keeps the words that were heard. The client can report where playback stopped
with `conversation.item.truncate`. Without that, the runner estimates it. Calls
also require a clean HTTP end and a single `response.completed` confirming the
same calls at their original output indices.

Before releasing any calls, the handler checks every function name against
that request's `tools` and `tool_choice`. Each argument string must contain
one JSON object with unique keys and finite numbers, matching the offered
parameter schema. Validation uses JSON Schema Draft 2020-12 offline with
local references only. One invalid call fails the whole turn.

The [loopback tests](test_responses.py) above also run the installed helper
under `python311._pth` without weights or a GPU.

## Stage and check Pocket TTS, Silero and Smart Turn

Run [build_pocket.py](build_pocket.py) on the build machine with Python
3.11 and network access. The standard library builder works on Windows and
Linux. It checks the [pinned sizes and SHA-256 hashes](pocket.py) before
publishing three files together in a new directory. Pocket TTS 4.0.1 uses
the public non-cloning `english_2026-10` model, its `alba` voice and the
`english_2026-09` tokenizer.

[build_vad.py](build_vad.py) stages the [verified](vad.py) Silero JIT and
Smart Turn v3.2 CPU graph together in a new directory. After the private
Python checks above, run these commands in PowerShell.

```powershell
python -B "$win/build_pocket.py" "$env:TEMP\tts"
python -B "$win/build_vad.py" "$env:TEMP\vad"
Move-Item "$env:TEMP\tts" "$runtime\tts"
Move-Item "$env:TEMP\vad" "$runtime\vad"
& "$runtime\python.exe" -I -B "$win/check_runtime.py" --pocket "$runtime\tts" --vad "$runtime\vad"
& "$runtime\python.exe" -I -B "$win/check_runtime.py" --pocket "$runtime\tts" --vad "$runtime\vad"
```

Each process starts with empty caches and blocks Python network requests.
It checks silence and resamples Pocket's synthetic 24 kHz speech to 16 kHz
for the real CPU detectors. All audio stays in memory.

Call `boubou_speech.prepare(pocket_dir=path_to_tts, vad_dir=path_to_vad)`
before importing the pipeline. It verifies all five files, binds Pocket to
its local assets and loads Silero from verified bytes during handler setup.
Use `--vad silero` with the bundled `smart-turn.onnx` path supplied by the
adapter. Set `--tts pocket`, `--pocket_tts_device cpu`,
`--pocket_tts_language english_2026-10` and `--pocket_tts_voice alba`.

## Visual C++ deployment

The speech builder pins Microsoft's Visual Studio 2026 x64 REDIST VSIX and
verifies [five DLLs by SHA-256](boubou_speech.py) from release 14.52.37029.
It replaces Python's older pair beside `python.exe` and redirects
scikit-learn's CRT and OpenMP preloads there. The server uses its own copies
of `msvcp140.dll`, `vcruntime140.dll` and `vcruntime140_1.dll` from the same
package. Players need no installer, administrator rights, developer tools
or PATH changes for these DLLs.

Before release, verify the publisher's [license and REDIST rights](https://learn.microsoft.com/en-us/visualstudio/releases/2026/redistribution#visual-c-runtime-files),
notices and signatures for every shipped file, including the wheels' private
`msvcp140-*.dll` dependencies. Test offline on a clean Windows 11 standard
account. [Local deployment](https://learn.microsoft.com/en-us/cpp/windows/choosing-a-deployment-method)
leaves servicing to BouBou. Track Microsoft fixes, update the VSIX and DLL
hashes together, rebuild and repeat the relocated checks.

## Convert Parakeet

Convert the [pinned Parakeet TDT 0.6B v3 archive](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3/resolve/541d1f99c6b0c3cd0b11a95167540bb8edefd82b/parakeet-tdt-0.6b-v3.nemo)
once on the build machine. Use 64-bit Python 3.11 with CPU PyTorch 2.11.0,
`nano-parakeet==0.2.1`, `safetensors==0.8.0` and `sentencepiece==0.2.2`.
The handler and tests also need the speech-to-speech wheel that
[requirements.lock](requirements.lock) names.

```sh
win=packaging/qwen/windows
work=/path/to/build-volume
source="$work/parakeet-tdt-0.6b-v3.nemo"
python3.11 -B "$win/build_parakeet.py" "$source" "$work/stt"
```

Use a new output directory. The builder checks the source SHA-256 before
reading weights and publishes `model.safetensors`, `tokenizer.model` and
`manifest.json` together after checking both output hashes. Only the build
and reference check need the NeMo file.

The stage includes [parakeet.py](parakeet.py).
Import `parakeet` and call `parakeet.install(path_to_stt)` before starting the pipeline with
`--stt parakeet-tdt --parakeet_tdt_device cpu`. This replaces the process's
`nano_parakeet.from_pretrained` entry for the pinned handler.
`parakeet.load_model(path_to_stt)` loads the recognizer directly. Stop the
runner before replacing files because the model keeps the weights mapped.

## Recognition checks

Run `python3.11 -B -m unittest discover -s packaging/qwen/windows` without
downloading model weights.

For a full comparison, use a synthetic mono 16 kHz WAV. The example uses
FFmpeg with Flite. Each run starts with empty model caches and prints the
SHA-256 of a nonempty transcription. The stock loader also needs 2.5 GB of
temporary disk space.

```sh
set -e
ffmpeg -f lavfi -i "flite=text='Please bring seven apples.':voice=slt" -ar 16000 -ac 1 "$work/sample.wav"
stock=$(TMPDIR="$work" python3.11 -B "$win/check_parakeet.py" --reference "$source" "$work/sample.wav")
mv "$work/stt" "$work/Moved STT"
converted=$(python3.11 -B "$win/check_parakeet.py" --bundle "$work/Moved STT" "$work/sample.wav")
test -n "$stock"
test "$stock" = "$converted"
```
