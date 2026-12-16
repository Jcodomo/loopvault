# Loopvault

Search GIFs from Giphy, Tenor, Google Images, Bing, Klipy and Reddit at once, and save the ones you like to an account.
Sign in with just your email: you get a link and a 6-digit code, no password.

Inspired by [ImageStash](https://github.com/BrianWeiHaoMa/ImageStash) (MIT), a Windows tray app
for your own reaction GIFs. Loopvault is a new Rust app, not a port of its code.

## Run

```powershell
copy .env.example .env   # add at least one GIF source key
cargo run --release
```

Open http://localhost:8080. Without SMTP settings, sign-in links and codes print in the console.

## Sources and safe search

| Source | Key needed? |
|---|---|
| Giphy | No (reads giphy.com search; set `GIPHY_API_KEY` to use the official API) |
| Tenor | No (reads tenor.com search; Tenor's API was shut down) |
| Bing Images (animated GIFs) | No |
| Imgur | none (reads imgur.com's animated search; plays Imgur's MP4 copy, which is much smaller) |
| Google Images (animated) | `SERPAPI_KEY` from serpapi.com. Results are cached for 24 hours and each search uses at most 2 SerpApi credits. The free "Google in browser" button opens the same search in your browser instead. |
| Klipy | `KLIPY_API_KEY` |
| Reddit | `REDDIT_CLIENT_ID` + `REDDIT_CLIENT_SECRET` |

Themes: Dark, Light and OLED black (picker in the header, saved to your account).

Quality: Data saver (GIFs play when clicked), Standard, or Best (plays the full-size original). Saved to your account.

Suggestions appear as you type (your recent searches, then Google's suggestions). Right-click a GIF for More like this, Google Lens, Copy GIF, Copy link, Save, Download and Open original.

Copy GIF copies the full-size GIF at its real width and height. In the desktop app it goes on the clipboard as the GIF file, so Discord, Slack and Explorer paste the animated GIF. Saving keeps the full-size GIF and its real dimensions.

Results load as still frames and animate when you hover over them (then keep playing). Scrolling down loads more
(Bing and Google go several pages deep; `GET /api/search?page=N`). The search bar stays at the top while you scroll.

Safe search (Strict, Moderate or Off) is saved per account (`GET/PUT /api/settings`), so the website and the
desktop app share it. Turning it off needs `confirm_adult: true` (the page asks you to confirm you're 18+).
Signed-out searches are always at least Moderate. With it off, Bing, Google, Reddit and Klipy return unfiltered
results; Giphy goes up to its R rating with a key; giphy.com and tenor.com apply their own site filter.

Saved GIFs can come from any site. The download button fetches only public internet addresses.

## API (shared by the web page and the coming desktop app)

| Call | What it does |
|---|---|
| `POST /api/auth/request {email}` | Emails a sign-in link and code |
| `POST /api/auth/verify {email, code, client}` | `client:"web"` sets a cookie; `client:"desktop"` returns `{token}` |
| `GET /api/search?q=&sources=giphy,klipy` | Searches the chosen (or all enabled) sources |
| `GET /api/saved` | Saved GIFs, newest first |
| `GET/PUT /api/settings` | The account's safe search level |
| `GET /api/saved?since=<unix>` | Sync feed: every change after that time, with `deleted` markers and `server_time` |
| `POST /api/saved` / `DELETE /api/saved/{id}` | Save / unsave |
| `GET /api/download?url=&name=` | Downloads a GIF from a supported source as a file |

Non-browser clients send `Authorization: Bearer <token>`.

## Windows desktop app

`desktop/` is a native Windows app (Rust, WebView2). Install it with `dist\Loopvault-Setup-0.1.0.exe`
(per-user, no admin), or build the installer with `installer\Loopvault.iss` in Inno Setup after
`cargo build --release` in `desktop/`.

- **Tray and hotkey:** it lives in the tray. Ctrl+Alt+G opens it from anywhere; if another program holds that,
  it uses the first free of Ctrl+Shift+G, Ctrl+Alt+L, Ctrl+Shift+Alt+G (Settings shows which). Closing the
  window keeps it in the tray; Quit is in the tray menu, with "Open GIF folder" and "Start with Windows".
- **Built-in server:** by default it runs the Loopvault server itself, on 127.0.0.1 only. No email is needed:
  the sign-in code goes straight back to the app. GIF source keys go in Settings.
  To share one account with the website and other PCs, turn the built-in server off in Settings and enter
  a hosted server's address.
- **Sync:** every saved GIF is kept in `Pictures\Loopvault\Saved`, checked every minute and after each
  save; unsaved GIFs are removed there too. The download button saves into `Pictures\Loopvault`.
- Settings, sign-in token and the built-in server's database: `%APPDATA%\Loopvault`.
