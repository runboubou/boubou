# BouBou download and setup

Open [index.html](index.html) in a browser from the extracted repository. Keep the [logo](../../assets/boubou-logo.png) in place. No build, server, account or microphone is required.

Choose **Windows** or **macOS**, download the sample file and open it. On Mac, simulate moving the app to Applications. Pause setup, run it in the background and reopen it from the toucan next to the clock. Resume and check the status. Select the icon again or press Escape to dismiss its menu. **More situations** covers interruptions, repair, login and removal.

| Website | Desktop |
| --- | --- |
| [Download and requirements](screens/download.png) | [Windows setup](screens/windows.png) · [Mac setup](screens/mac.png) |
| [Before and after](index.html#mac/compare) | [Background menu](screens/menu.png) · [Repair](screens/repair.png) |

Append `#windows/web`, `#mac/setup` or `#windows/repair` to select a scene. Insert `?still` before the fragment to freeze progress. Restart returns to the download page.

All downloads, checks and changes are simulated. Hardware and sizes are illustrative. The navigation and captions are for review only. Each integrating app owns its own screens, controls, copy and screenshots. See [Spec #259](https://github.com/runboubou/boubou/issues/259) for the handoff.

The [Mailbox v1 example](exchange.json) is independent of this UI. Run `cargo test --locked --test desktop_preview` to check the messages with the Rust parser. This verifies the example only. A real session still has to progress from pending to ready and handle the first request.
