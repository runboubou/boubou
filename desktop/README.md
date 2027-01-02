# Install BouBou

For a [signed release](https://runboubou.com/download), choose the graphical installer or the terminal command. Both install Desktop, the `boubou` command, the local API and matching inference workers. Models download on demand.

| System | Graphical install | Terminal |
| --- | --- | --- |
| macOS 15+ on Apple silicon | Open BouBou on the disk image. For a first install, you can also drag it to Applications. | zsh mounts the same image. |
| Windows 11 x64 | Run `BouBou-Setup.exe` as your regular user. | PowerShell runs Setup silently. |
| Linux x86-64 with glibc (tested from 2.35) | Extract the archive and open BouBou, or open **BouBou Installer** after installing the deb or rpm. | Paste the command into Bash as your regular user. Use curl, GNU tar, gzip and sha256sum. |

First use requires internet access. An earlier published installer can still activate after a new release if BouBou can verify it and it has not been withdrawn. Use the current download for updates. An approved copy starts offline.

## First use

After a terminal install, run `boubou list` or [try a model](../cli/README.md) in the same window. To approve an app’s download, open BouBou from the Mac menu bar, Windows tray or Linux Applications menu. [Game Link](../game-link/README.md) supports Mac and Windows.

- **Mac.** BouBou uses `~/Applications` or `/Applications`. With Homebrew, start with either `boubou list` or the app. After a graphical install, if zsh cannot find the command, choose **More → Add boubou to PATH…** and open a new terminal.
- **Windows.** Setup adds `%LOCALAPPDATA%\BouBou\bin` to your user PATH. Text generation needs a supported NVIDIA GPU.
- **Linux.** Use a writable local home that supports execution and file locks. Desktop needs GTK 3. The CLI and service work without a display. Without a systemd user session, open BouBou or run [`boubou serve`](../server/README.md#start-a-local-server).

On Mac and Linux, the installer can add `~/.local/bin` to your shell profile for future terminals. If your current terminal still cannot find `boubou`, the install script can add a small launcher in `/usr/local/bin`. It may ask for administrator permission for this step only. The launcher runs the current account’s installation. If you decline, your PATH lacks that directory or another command takes precedence, use the full path printed by the installer.

Check for the installed version before running a model. An empty pipe can return success even when curl failed. Use `type boubou` to check for an alias or a shell function. If Bash still tries an old path after you removed a different copy, run `hash -r` once.

## Updates

**Open at Login** and **Automatic Updates** start enabled where the system allows them. Change either in **More**. The desktop prepares a complete update in the background and tries to install it at the next start. Once the download is verified, choose **Update Now** to switch sooner. Finish work first, including connected games and independent commands. An unavailable update leaves the installed version usable.

## Repair or remove

Finish active tasks and stop any manual server using the installation. Run the latest installer to repair or update. An administrator must change a protected Mac copy.

The terminal installer’s optional `/usr/local/bin/boubou` launcher is shared. Removing the app for one account keeps it for others. If nobody uses it, an administrator can remove that file after checking it is the BouBou launcher. Homebrew does not install this shared file.

[Models](../cli/README.md#model-storage) stay by default. Third-party licenses are in the application's `licenses` folder, under `Contents/Resources` on Mac.

- **Mac.** For a Homebrew install, run `brew uninstall boubou` to remove Desktop and the command. For a direct install, quit BouBou and move BouBou.app to the Trash in Finder. Both preserve your models and settings.
- **Windows.** Use **Installed apps**. Move personal files out of `%LOCALAPPDATA%\BouBouApp` before removal. If Setup cannot identify this folder, close BouBou, rename the folder and retry. If an update finds extra files, check `%LOCALAPPDATA%\BouBou\incomplete-*` for the saved copy.
- **Linux.** Run `boubou --uninstall` to remove the app. Add `--remove-models` to delete managed models too. Removing the deb or rpm removes only the installer.
