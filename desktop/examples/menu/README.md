# BouBou menu preview

Open [reference.html](reference.html) from a checkout to compare the layout on macOS and Windows. Run the native preview on either platform from the repository root.

```sh
cargo run --locked -p boubou-desktop --example menu
cargo run --locked -p boubou-desktop --example menu -- storage
```

The example opens a separate menu bar or tray icon called **BouBou Menu Preview**. Quit from its menu. The desktop and preview share [the row model](../../menu/mod.rs), the native controls and the platform icons. On macOS, More opens a system submenu. On Windows, use Right to enter More and Left or Escape to go back.

The example uses sample data. Buttons change only that process. They never start a server, access the microphone, remove files, change startup settings or apply updates. The developer link in the browser reference opens the docs. The native preview shows the destination.

| To see | Scene |
| --- | --- |
| Default menu and settings | `menu`, `idle`, `game`, `more`, `quit` |
| First request and progress | `consent`, `checking`, `download`, `paused`, `transfers`, `setup-paused` |
| Recovery | `offline`, `disk`, `memory`, `microphone`, `disconnected`, `unavailable`, `unknown`, `failed`, `interrupted` |
| Removable AI files | `storage`, `empty` |

On a machine without a desktop, inspect the same rows and replay actions by title.

```sh
cargo run --locked -p boubou-desktop --example menu -- --dump menu
cargo run --locked -p boubou-desktop --example menu -- --dump menu "Audiobook Reader"
cargo test --locked -p boubou-desktop --example menu
```

[The desktop](../../activity.rs) reads the local Runtime snapshot. It shows activity and preparation for each operation, including unnamed API requests. Desktop sends approval, pause, resume and cancellation to the Runtime with the token for the displayed request. **Not Now** declines that request. Closing the menu leaves the decision pending. Game Link setup and retry remain separate.

Selected file removal, reconnect and automatic updates are [sample actions](main.rs). The desktop never turns a selection into a whole-cache removal.
