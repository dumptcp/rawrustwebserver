# Raw Rust Web Server

A fast static file server written in Rust with no web framework ([Tokio](https://tokio.rs) and a hand-written HTTP/1.1 layer). It runs behind Cloudflare, which adds HTTPS for your visitors. Run a few commands, and your site is live.

**Benchmark:** 715,813 requests per second (home page with Brotli, 256 connections). See [Benchmarks](#benchmarks).

---

## Step 1 — Install Rust + update your server

These steps are for Ubuntu and Debian. Run these in your terminal, one at a time. If a command says `sudo: command not found`, you are already root: run it without `sudo`.

```bash
sudo apt update && sudo apt upgrade -y
```

```bash
sudo apt install -y build-essential curl git
```

> ⚠️ **Warning:** the reboot below will take your server offline for a minute or two while it restarts.

```bash
sudo reboot
```

Reconnect to your server after it comes back up, then continue:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y
```

```bash
. "$HOME/.cargo/env"
```

Check it worked (you need Rust 1.88 or newer, and rustup installs the latest):

```bash
cargo --version
```

---

## Step 2 — Download and build

```bash
cd ~ && git clone https://github.com/dumptcp/rawrustwebserver.git
```

```bash
cd ~/rawrustwebserver
```

> 💡 **Less than 1 GB of RAM?** (`free -m` shows it.) Add a temporary swap file first, or the build can run out of memory. It lasts until the next reboot:
>
> ```bash
> sudo fallocate -l 1G /swapfile && sudo chmod 600 /swapfile && sudo mkswap /swapfile && sudo swapon /swapfile
> ```

```bash
cargo build --release --locked
```

The first build downloads what it needs and takes a few minutes. The finished program is `target/release/rawstatic`.

---

## Step 3 — Add your website files

Your website goes in `/root/www`, and the home page must be `/root/www/index.html`:

```
/root/www/
├── index.html
├── style.css
└── about/
    └── index.html
```

Create the folder:

```bash
sudo mkdir -p /root/www
```

Then upload your files into it, for example with FileZilla or WinSCP (log in as `root`). No website yet? Make a test page:

```bash
echo '<h1>It works</h1>' | sudo tee /root/www/index.html
```

---

## Step 4 — Set up Cloudflare

This server is made to sit behind Cloudflare. In your Cloudflare dashboard:

1. **DNS:** point your domain at your server's IP address and leave the record **Proxied** (orange cloud).
2. **SSL/TLS → Overview:** set the encryption mode to **Flexible**.
3. **SSL/TLS → Edge Certificates:** turn on **Always Use HTTPS**, so visitors who type `http://` are moved to `https://`.

Flexible is required. This server speaks plain HTTP on port 80, and Cloudflare adds HTTPS for your visitors. With **Full** or **Full (strict)**, Cloudflare tries to reach your server over HTTPS and your visitors get an error page.

Optional: Cloudflare doesn't keep copies of your pages on its own. To let it keep them as long as browsers do, add a Cache Rule (Caching → Cache Rules) set to **Eligible for cache**, with Edge TTL **Use cache-control header if present** and Browser TTL **Respect origin**.

---

## Step 5 — Open the firewall for Cloudflare

> ⚠️ **Warning:** this firewall lets **only Cloudflare** reach your website, so finish Step 4 first. Everything else coming in is blocked, except SSH.

Check which port your SSH uses. It's the number after the colon, usually `22`:

```bash
sudo ss -ltnp | grep sshd
```

If it isn't `22`, open the firewall file and change `SSH_PORT` at the top. Leave `WEB_PORT` at 80.

```bash
nano ~/rawrustwebserver/cloudflare.conf
```

> ⚠️ **Warning:** a wrong `SSH_PORT` locks you out of your server. After loading the firewall, open a second SSH window and make sure you can log in before you close the first one.

Load the firewall:

```bash
sudo apt install -y nftables
```

```bash
sudo nft -f ~/rawrustwebserver/cloudflare.conf
```

Verify it's active:

```bash
sudo nft list table inet webfw
```

The rules are gone after a reboot unless you save them. To keep them:

```bash
sudo cp ~/rawrustwebserver/cloudflare.conf /etc/nftables.conf
```

```bash
sudo systemctl enable nftables
```

---

## Step 6 — Run the server

```bash
cd ~/rawrustwebserver
```

```bash
sudo ./target/release/rawstatic
```

It's ready when it prints `listening on` with port 80, for example `listening on [::]:80 with 4 per-core workers`. To check, open a second terminal and run:

```bash
curl -s http://127.0.0.1/ | head
```

You should see your home page. Visitors can now open `https://yourdomain`. This runs the recommended version, `cache-all`. To run another one, see [Pick a version](#pick-a-version).

---

## Step 7 — Keep it running

The server stops when you close the terminal. To keep it running in the background and start it on every boot, stop it first (`Ctrl+C`), then paste this whole block:

```bash
sudo tee /etc/systemd/system/rawstatic.service >/dev/null <<EOF
[Unit]
Description=Raw Rust web server
After=network.target

[Service]
ExecStart=$HOME/rawrustwebserver/target/release/rawstatic
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF
sudo systemctl daemon-reload && sudo systemctl enable --now rawstatic
```

| To | Run |
|---|---|
| Restart (after you change your site) | `sudo systemctl restart rawstatic` |
| Stop | `sudo systemctl stop rawstatic` |
| See what it printed | `sudo journalctl -u rawstatic -n 50` |

---

## Pick a version

The server has 8 versions. They differ in how long browsers keep your files, and in whether the server compresses files itself. It runs `cache-all` unless you pick another one with `MODE`, and you don't need to build again:

```bash
sudo env MODE=cache-1-minute ./target/release/rawstatic
```

With the service from Step 7, add the line `Environment=MODE=cache-1-minute` under `[Service]` in `/etc/systemd/system/rawstatic.service`, then run `sudo systemctl daemon-reload && sudo systemctl restart rawstatic`.

| MODE | Compression | HTML cache | Asset cache | Best for |
|---|---|---|---|---|
| `cache-all` | ✅ Yes | 5 minutes | 1 year | **Recommended.** Most sites |
| `cache-1-minute` | ✅ Yes | 1 minute | 1 year | Blogs and news, pages that change daily |
| `cache-assets-only` | ✅ Yes | Checked every visit | 1 year | Pages that must always be fresh |
| `no-cache+compression` | ✅ Yes | None | None | Testing, with compression |
| `no-cache` | ❌ No | None | None | Testing and debugging |
| `cache-all-no-compression` | ❌ No | 5 minutes | 1 year | Let Cloudflare compress, less CPU |
| `cache-1-minute-no-compression` | ❌ No | 1 minute | 1 year | Frequent edits, less CPU |
| `cache-assets-only-no-compression` | ❌ No | Checked every visit | 1 year | Always-fresh pages, less CPU |

**Legend:**
- **Compression ✅** = the server keeps Brotli and gzip copies of your text files (HTML, CSS, JavaScript, JSON, SVG) and sends each visitor the smallest one their browser can read. Every browser can read gzip. Pictures, video, and zip files are sent as they are.
- **Compression ❌** = every file is sent as it is, and Cloudflare compresses text for your visitors. Startup uses less CPU.
- **HTML cache** = how long browsers keep your pages. `cache-all` also lets an old page show for one more minute while the new one loads, or for up to a day if your server is down.
- **Asset cache** = how long browsers keep pictures, CSS, JavaScript, and fonts.
- **Checked every visit** = the browser asks each time, and the server answers with a quick `304 Not Modified` when nothing changed.
- **Video and audio** = every version supports seeking, which Safari on iPhone, iPad, and Mac needs to play them.

---

## Notes + Tips and Tricks

- This is a **static** server. It serves HTML, CSS, JS, images, video, and other files. It does **not** run PHP, Python, or other server-side code. A form that sends data to it gets `405 Method Not Allowed`.
- Files are read once, at startup. After changing anything in `/root/www`, restart the server. Build again only after `git pull` or after you change `main.rs` or `Cargo.toml`.
- Changed a CSS file, script, or picture, but visitors still see the old one? Those are kept for a year. Give the file a new name (or link to `style.css?v=2`), and purge Cloudflare (Caching → Configuration → Purge Everything).
- `/about` and `/about/` both open `about/index.html`.
- For your own "page not found" page, put a `404.html` in `/root/www`. Start the links inside it with `/` (for example `/style.css`).
- Names that start with a dot (`.env`, `.git`) are never served. The `.well-known` folder is.
- Fonts, scripts, analytics, and embeds such as YouTube work from any `https://` address. To make that stricter, edit `CONTENT_SECURITY_POLICY_VALUE` in `main.rs`.
- Files over 2 MB are read from disk instead of memory. Video and audio still play and seek.
- Out of memory? Start it with a smaller cache: `sudo env CACHE_MEMORY=128M ./target/release/rawstatic`.
- `port 80 is already in use`? Another web server has port 80. Stop it with `sudo systemctl disable --now nginx` (or `apache2`).
- To update: `cd ~/rawrustwebserver && git pull`, then build again (Step 2) and restart.
- A build acting strange? Run `cargo clean` in the folder, then build again.
- To remove the firewall: `sudo nft delete table inet webfw`.
- The steps are for Linux. The server also builds on macOS and Windows for testing, but `cloudflare.conf` is for Linux only.

---

## Settings

Most sites need none of these. To use one, put it in front of the command, like `sudo env CACHE_MEMORY=512M ./target/release/rawstatic`. With the service, add a line such as `Environment=CACHE_MEMORY=512M` under `[Service]`, then run `sudo systemctl daemon-reload && sudo systemctl restart rawstatic`.

| Setting | Default | What it does |
|---|---|---|
| `MODE` | `cache-all` | Which version runs. See [Pick a version](#pick-a-version) |
| `ROOT` | `/root/www` | The folder with your website |
| `CACHE_MEMORY` | ¼ of RAM | Memory for your files and their compressed copies, like `256M` or `1G`. Files that don't fit are read from disk |
| `MAX_IN_MEMORY` | `2097152` (2 MB) | Files bigger than this many bytes are always read from disk |
| `MAX_CONNECTIONS` | no limit | Connections served at once. Extra ones get `503 Service Unavailable` |
| `KEEP_ALIVE` | `120` | Seconds an idle connection stays open |

---

## Benchmarks

Requests per second for each server running `cache-all`, on the same machine (higher is better):

| Test | rawrust (this server) | [actix](https://github.com/dumptcp/rustwebserver) | [golang](https://github.com/dumptcp/golangwebserver) |
|---|---:|---:|---:|
| Home page with Brotli, 256 connections | **715,813** | 599,974 | 508,184 |
| Home page uncompressed, 256 connections | **472,350** | 459,861 | 429,407 |
| Home page with Brotli, 4,096 connections | **386,559** | 366,650 | 371,058 |

- **Response time** (home page with Brotli, 256 connections): half of all responses came back within 0.31 ms (rawrust), 0.40 ms (actix), and 0.40 ms (golang), and 99% within 0.50, 0.76, and 1.79 ms.
- **Memory:** 8.4, 11.3, and 17.8 MB at 256 connections, and 24.1, 78.6, and 44.0 MB at 4,096 connections.
- actix is the same kind of server built on [Actix Web](https://actix.rs), and golang is the [Go version](https://github.com/dumptcp/golangwebserver).

**How it was measured:** on Nov 24, 2026, on one dedicated server (Intel Xeon E-2388G, 8 cores / 16 threads, 62 GiB RAM, Ubuntu 26.04.1). Each web server ran alone on 4 cores / 8 threads with no logging, serving the same 7-file site over 127.0.0.1, and the load tool ([oha](https://github.com/hatoo/oha) 1.17.0) ran on the other 4 cores / 8 threads. The home page is 13,976 bytes, or 3,128 bytes with Brotli. Each 256-connection number is the median of three 10-second runs after a 3-second warm-up. The 4,096-connection numbers come from one 10-second run. Your numbers will differ: a real server has a network and Cloudflare in between.

---

## License

MIT — see [LICENSE](LICENSE).
