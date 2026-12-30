# owlery.io

A small static site: plain HTML sharing `style.css`, with no JavaScript, no build step and
no third-party requests. The files work directly from a web root.

| Path | What it says |
|---|---|
| `/` | What Owlery is, and what it is not |
| `/sftp-client-linux/` | What Owlery does as an SFTP client, in more detail |
| `/switch-from-filezilla/` | The importer step by step, what it writes and what it leaves behind |
| `/winscp-for-linux/` | What carries over from WinSCP and what does not |
| `/transmit-for-linux/` | The same for Mac users leaving Transmit |
| `/guides/resume-interrupted-sftp-upload/` | How Owlery resumes, and `reput`/`reget` and rsync for everyone else |
| `/guides/proxyjump/` | `ssh -J`, `ProxyJump` in `~/.ssh/config`, and why Owlery needs no setup for it |
| `404.html` | Not indexed |

`sitemap.xml` lists the seven indexable pages and `robots.txt` points to it. Add a page to
both, and to the footer of every page, when one is added.

## Rules

- **Every instruction must match the real app.** Labels are quoted from `crates/owlery-gtk`
  and shortcuts from `keymap.rs`. When a label or default key changes, grep `site/` for it.
- Pages about another app state only what Owlery does and does not do, plus undisputed facts
  about that app. No prices and no version numbers of other products.
- **An honest answer beats a confident half-answer.** Say what is missing.
- **Tokens, not hex.** The CSS uses the same custom properties as the app palette.
- Keep the `email_off` comments around each page body. Without them Cloudflare rewrites the
  email links and adds a script.
- Keep `fonts/OFL.txt` with the fonts.
- The owlet mark is inline SVG in every page's header and matches the installed app icon.
  A change to it is a change to each file.
- The app captures in `screenshots/` show the running application with test files, made-up
  hosts and throwaway keys. Review names, paths, hostnames and metadata before replacing
  them. Most have a `-dark` version for dark mode. The two transfer images also appear in
  the AppStream metadata.
- `screenshots/social.png` is the picture shown when a page is shared. It uses the same owl
  as the home page.
- `.night` keeps the dark palette in both color schemes. Only the transfer animation moves,
  and it stops for people who ask for reduced motion.

## Release copy

The pages here are the source for `scripts/stage-site.py`, which fills in the version, the
download links and the signing fingerprint from `Cargo.toml` and its arguments. It writes
to a new directory. It never deploys or edits `site/`.

```bash
python3 scripts/stage-site.py target/launch-preview/site
python3 -m http.server --bind 127.0.0.1 --directory target/launch-preview/site 8080
```

For a release, pass `--fingerprint` with the full primary key fingerprint printed by the
signed build. Compare it with `owlery-release.asc`, then check every link and the download
instructions from a signed-out browser.
