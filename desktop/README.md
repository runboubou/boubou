# Install BouBou

The graphical installer and terminal command install the same app, CLI, local API and inference workers. Use one OS account. Models download only when needed. [Game Link](../game-link/README.md) runs on Apple silicon and Windows.

| System | Graphical installation | Terminal |
| --- | --- | --- |
| macOS 15 or later on Apple silicon | Open BouBou on the disk image. For a first install you can also drag it to Applications. | The zsh command mounts the same disk image. |
| Windows 11 x64 | Open `BouBou-Setup.exe` as your usual user. | The PowerShell command runs the same Setup silently. |
| Linux x86-64 with glibc (tested from 2.35) | Extract the archive and open BouBou. With a native package, open **BouBou Installer** from Applications. | The Bash command needs curl or wget, GNU tar, gzip and sha256sum. Use a writable local home with executable storage and file locks. Run it without sudo. |

Use only commands generated for a signed release. Each command checks the exact download and rechecks the offer before opening it. If the offer changes or expires, get a fresh command. This repository contains the [command generator](packaging/commands.py). The [release channel](https://github.com/runboubou/boubou/issues/1284) must authorize an installation before it can start. A local package check does not authorize a release.

## First use

Open BouBou to approve an app’s request. Review the app name and download size. For direct use, try `boubou list` or [run a model](../cli/README.md). A direct run can download the selected files without starting a server. Use [`boubou serve`](../server/README.md#start-a-local-server) to host the API yourself.

- **Mac.** Look for BouBou in the menu bar. The installer reuses the installed copy in `/Applications` or `~/Applications`. If the installed copy is read-only, it can still launch. Ask the administrator who manages that copy to run the installer for repairs. If the command is missing from a new zsh login shell, choose **More → Add boubou to PATH…**. This adds `~/.local/bin` to `~/.zprofile`.
- **Windows.** Look in the system tray. Setup puts the programs in `%LOCALAPPDATA%\BouBouApp\current`. Only the launcher directory `%LOCALAPPDATA%\BouBou\bin` goes on the user PATH.
- **Linux.** Open BouBou from Applications. The GTK 3 panel can close while the service keeps working. Without a panel the API can check existing files. Use `boubou pull` to stage missing files. The command and user service point to `~/.local/opt/boubou/boubou`. The installer can add `~/.local/bin` to Bash startup files. Without a systemd user manager, start the API with `boubou serve` or open the panel.

The pasted command updates the current terminal too. If another command has the same name, use the full path printed by the installer. BouBou leaves existing aliases and other programs in place.

## Repair or remove

Open the installer again to repair or change versions. Finish active work and stop any manual server using the installation before trying again. A working installation can start offline. Keep [models and service credentials](../cli/README.md#model-storage) separate when making a backup.

Use **More → Uninstall BouBou…** on Mac or Linux, or **Installed apps** on Windows. On Linux you can also run `boubou --uninstall`. Models stay by default. Use `boubou --uninstall --remove-models` to remove managed models too. Removing the separate Linux **BouBou Installer** package only removes the installer.

Keep personal files outside the program folder. Windows refuses removal if it cannot identify the contents. Move any files you added out of `%LOCALAPPDATA%\BouBouApp` and retry. If the installation is damaged, run Setup again. When replacing an unrecognized tree, Setup saves it in `%LOCALAPPDATA%\BouBou\incomplete-*`. Linux leaves unverified files in `~/.local/opt/boubou/releases`.

## Check a package

Build the [Mac app](packaging/macos/stage.py), [Windows Setup](packaging/windows/release.py) or [Linux archive](packaging/linux/stage.py) with the workspace version. Distributable builds need `BOUBOU_RELEASE_KEY`, the unpadded Base64url encoding of the 32-byte Ed25519 public key. Keep signing keys outside the build.

On Mac, [sign the staged app](packaging/macos/package.py) before testing it. For a local packaging check, build without `BOUBOU_RELEASE_KEY` and use `--ad-hoc`. A distribution build requires Developer ID signing and notarization.

Run `BouBou --setup-check` from the Mac bundle’s `Contents/MacOS` or the extracted Linux directory. On Windows, Setup runs `boubou-desktop.exe --setup-check VERSION` and checks the matching CLI. These checks start a temporary API and probe the workers without downloading models. For Linux, inspect `linux-x64.json` for the loader, libraries and symbol versions used by each program. [Native wrappers](packaging/linux/wrappers.py) take that same extracted directory.
