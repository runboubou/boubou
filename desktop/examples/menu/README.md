# BouBou menu preview

Open [reference.html](reference.html) from a checkout to compare the layout on macOS and Windows. Run the native preview on either platform from the repository root.

```sh
cargo run --locked -p boubou-desktop --example menu
cargo run --locked -p boubou-desktop --example menu -- storage
```

The example opens a separate menu bar or tray icon called **BouBou Menu Preview**. Quit from its menu. The example and the desktop share the same icon on each platform. AppKit tints the macOS toucan to match the menu bar. Windows loads the color icon at the system size.

The example uses sample data. Buttons change only that process. They never start a server, access the microphone, remove files, change startup settings or apply updates. The developer link in the browser reference opens the docs. The native preview shows the destination.

| To see | Scene |
| --- | --- |
| Default menu and settings | `menu`, `idle`, `game`, `more`, `quit` |
| First request and progress | `consent`, `checking`, `download`, `paused`, `transfers`, `setup-paused` |
| Recovery | `offline`, `disk`, `memory`, `microphone`, `disconnected`, `unavailable` |
| Removable AI files | `storage`, `empty` |

On a machine without a desktop, inspect the same rows and replay actions by title.

```sh
cargo run --locked -p boubou-desktop --example menu -- --dump menu
cargo run --locked -p boubou-desktop --example menu -- --dump menu "Audiobook Reader"
cargo test --locked -p boubou-desktop --example menu
```

[model.rs](model.rs) builds the rows for both renderers. [main.rs](main.rs) supplies the examples and maps the existing Game Link status type on supported targets. The example uses row positions only within a fixed sample. They confer no identity or authority over real jobs or files.
