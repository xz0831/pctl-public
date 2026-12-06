# Reader browsing example

Open [index.html](index.html) for the interactive Reader browsing prototype. The interface, documents, and media in the example are simulated. Use the theme toggle and the Browse and Return controls to explore the flow.

[delivery.html](delivery.html) is a self-contained copy for the PCTL document service. From the repository root, regenerate it with:

```sh
node examples/reader-browse/make_delivery.mjs
```

With Chrome for Testing available through the `CHROME` environment variable, exercise the sealed page with a built PCTL binary and tmux:

```sh
node examples/reader-browse/verify_served.mjs target/release/pctl "$(command -v tmux)"
```

[reader_browse_native.rs](../reader_browse_native.rs) projects native Reader output through the ANSI parser and ratatui's test backend. The native Reader keeps navigation in `mdv::view::Reader` and leaves media rendering to the application's existing engines.
