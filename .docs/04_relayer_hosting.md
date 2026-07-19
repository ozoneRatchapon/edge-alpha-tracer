# 04 — Relayer Hosting for Public Deploy

> Deployment options for `relayerd` so a production Cloudflare Worker can reach it
> via `SOLANA_INTENT_BROKER_URL`. Local dev (`scripts/smoke-tick.sh`) is validated;
> this doc covers the step beyond that — a public, HTTPS-reachable relayer.

---

## 1. Why Hosting Is Needed

The Cloudflare Worker runs on the edge and dispatches `EXECUTE_HEDGE` intents by
POSTing to `SOLANA_INTENT_BROKER_URL`. In local dev that points at
`http://127.0.0.1:8788`. A deployed Worker cannot reach `127.0.0.1` — it needs a
public URL. The relayer must therefore be hosted somewhere with:

- A **public hostname + TLS** (Cloudflare fetches HTTPS endpoints; plain HTTP
  from a Worker is blocked by the runtime on most routes).
- The **`relayerd` binary** running and reachable.
- **Secrets** injected at boot: `RELAYER_RPC_URL`, `RELAYER_KEYPAIR` (or
  `RELAYER_KEYPAIR_FILE`).
- A **readiness probe** path — the relayer already implements
  `GET /healthz` (liveness) and `GET /readyz` (readiness, 200 only when the
  signer is loaded + RPC reachable), so any orchestrator can probe them.

---

## 2. Deployment Artifacts (already in the repo)

| File | Purpose |
|---|---|
| `Dockerfile.relayer` | Multi-stage image: builds `relayerd` from the workspace, runs it in a slim Debian image as non-root, with a `HEALTHCHECK` probing `/healthz`. |
| `.dockerignore` | Keeps the build context lean and guarantees no secrets (`.dev.vars`, key files) enter the image. |

Build context is the **repo root** (the relayer has a path-dep on `katgpt-core`,
so the whole workspace is the dependency graph):

```sh
docker build -f Dockerfile.relayer -t edge-alpha-tracer-relayer:latest .
```

Run locally to smoke-test the image:

```sh
docker run --rm -p 8788:8788 \
  -e RELAYER_RPC_URL=https://api.devnet.solana.com \
  -e RELAYER_KEYPAIR='<base58 64-byte keypair>' \
  edge-alpha-tracer-relayer:latest
```

The image is generic — it runs on any Docker-capable host. The sections below
cover the concrete hosting options with tradeoffs.

---

## 3. Hosting Options Compared

| Option | Time-to-deploy | Cost | TLS | Best for |
|---|---|---|---|---|
| **Fly.io** | ~5 min | free tier covers this easily | automatic (Let's Encrypt) | **recommended** — fastest path, native Docker, free TLS |
| **Railway** | ~5 min | free/hobby $5/mo | automatic | PaaS convenience, no Dockerfile wrangling |
| **Render** | ~5 min | free tier exists (sleeps) | automatic | simple web service deploys |
| **Google Cloud Run** | ~10 min | generous free tier | automatic | if already on GCP; scales to zero |
| **Bare VPS** (Hetzner/DigitalOcean) | ~30 min | $4–6/mo | manual (Caddy/nginx + certbot) | full control, predictable cost |

### Recommendation: **Fly.io**

Reasons:
- **Native Docker input** — `fly deploy` consumes `Dockerfile.relayer` directly,
  no extra config beyond a region + the secrets.
- **Free TLS** with a `<name>.fly.dev` hostname out of the box — no certbot,
  no DNS dance for the demo.
- **Free tier** comfortably runs a single 256 MB VM that idles between intents.
- **First-class secrets** via `fly secrets set` — the keypair never touches disk
  or git.
- **Scales to zero** is *off* by default for a paid VM (good — the relayer must
  be reachable instantly when a mispricing fires), and can be enabled on free
  if cost is a concern and a few seconds of cold-start is acceptable.

The tradeoff: Fly.io traffic from the Cloudflare edge adds a small fixed latency
(the relayer is in one region by default). For a hackathon demo this is
invisible; for a latency-sensitive prod deploy, consider co-locating the relayer
region with the Solana RPC region and adding a multi-region replica.

---

## 4. Step-by-Step: Deploy on Fly.io

### 4.1 One-time setup

```sh
# Install flyctl (macOS)
brew install flyctl

# Log in (opens browser)
fly auth login
```

### 4.2 Create the app (from repo root)

Create `fly.toml` next to `Dockerfile.relayer`:

```toml
# fly.toml — Edge-Alpha Tracer relayer deployment.
app = "edge-alpha-tracer-relayer"   # change to a globally-unique name
primary_region = "iad"               # pick a region near your Solana RPC

[build]
  dockerfile = "Dockerfile.relayer"

[http_service]
  internal_port = 8788
  force_https = true                 # redirect HTTP -> HTTPS
  auto_stop_machines = false         # keep the relayer hot (intents are low-latency)
  auto_start_machines = true
  min_machines_running = 1

  [http_service.concurrency]
    type = "requests"
    hard_limit = 50
    soft_limit = 25

[[http_service.checks]]
  grace_period = "10s"
  interval        = "30s"
  method          = "get"
  path            = "/healthz"
  timeout         = "3s"
```

Then:

```sh
fly launch --no-deploy        # registers the app, validates config
fly deploy                    # builds the image remotely and deploys
```

### 4.3 Set the secrets

Never put the keypair in `fly.toml` or git. Set it as a Fly secret — it is
injected into the VM environment at boot:

```sh
fly secrets set \
  RELAYER_RPC_URL="https://api.mainnet-beta.solana.com" \
  RELAYER_KEYPAIR="<base58 64-byte keypair>"
```

Redeploy is not required for secret changes — Fly restarts the VM with the new
environment.

### 4.4 Verify

```sh
# Liveness
curl -sf https://edge-alpha-tracer-relayer.fly.dev/healthz
#   -> {"ok":true}

# Readiness (200 only when signer loaded + RPC reachable)
curl -sf https://edge-alpha-tracer-relayer.fly.dev/readyz
#   -> {"ready":true,"pubkey":"..."}
```

### 4.5 Wire the Worker

Set the worker's secret to point at the deployed relayer:

```sh
cd edge-worker
npx wrangler secret put SOLANA_INTENT_BROKER_URL
#   paste: https://edge-alpha-tracer-relayer.fly.dev
```

---

## 5. Secrets Handling — Critical

The relayer signs on-chain transactions with the loaded keypair. A leaked
keypair means drained funds. Hard rules:

1. **Never** put the keypair in `fly.toml`, `wrangler.jsonc`, git, or any
   build arg. Use the host's secret store (`fly secrets set`,
   `railway variables`, Render dashboard, Cloud Run secret manager).
2. The `.dockerignore` already excludes `.dev.vars`, `*.pem`, `*.key`, etc. —
   verify this holds if you add new secret file patterns.
3. Use a **dedicated relayer keypair** with the minimum SOL needed for fees —
   not your main wallet. The devnet demo keypair in `~/.config/solana/id.json`
   is fine for the hackathon; rotate to a fresh, funded, dev-only keypair for
   any public deploy.
4. Rotate the keypair if anyone leaves the team or any machine with access is
   compromised.

---

## 6. Production Hardening Checklist

- [ ] `RELAYER_RPC_URL` points at a **paid** Solana RPC (Helius, QuickNode, Triton)
      — `api.mainnet-beta.solana.com` rate-limits aggressively and will cause
      `EXECUTE_HEDGE` submission failures under load.
- [ ] The relayer VM region is **co-located** with the Solana RPC region to
      minimize submit latency.
- [ ] `auto_stop_machines = false` on Fly (or equivalent "always-on" elsewhere)
      — the relayer must answer the Worker's POST instantly during a live match.
- [ ] Observability: Fly log drain or equivalent into a log aggregator; alert on
      `readyz` returning non-200 for > 1 min.
- [ ] Firewall / allow-list: if the host supports it, restrict `/intent` to the
      Cloudflare Worker egress IPs. (`/healthz` and `/readyz` can stay open for
      probes.)
- [ ] The on-chain `hedge_program` the relayer targets is on **mainnet** (not
      devnet), and `SOLANA_PROGRAM_ID` in `wrangler.jsonc` matches it.
- [ ] The relayer keypair is a **dedicated** funded address, not the operator's
      primary wallet.

---

## 7. Honest Caveats

- **The `Dockerfile.relayer` is unverified by build** on the development
  machine (Docker is not installed locally). The structure is standard
  multi-stage with workspace-wide build context; the dependency-caching stub
  pattern uses `touch` to invalidate the workspace crates after the stub build.
  The first real `fly deploy` / `docker build` is the validation gate — expect
  to fix small path or layer issues on first build.
- **Latency**: a single-region relayer adds a fixed network hop from the
  Cloudflare Worker edge to the relayer region. For the demo this is invisible;
  for a prod latency-sensitive deploy, benchmark the Worker→relayer→RPC round
  trip and consider multi-region.
- **The relayer is stateless** apart from the in-memory signer, so horizontal
  scaling is safe once the keypair is shared (same keypair across replicas is
  fine — they sign the same intent idempotently via the on-chain audit hash).

---

## 8. Demo vs Production — At a Glance

| | Demo / hackathon | Production |
|---|---|---|
| Relayer host | local (`127.0.0.1:8788`) | Fly.io / Railway / etc. (public HTTPS) |
| `RELAYER_RPC_URL` | `api.devnet.solana.com` | paid RPC (Helius/QuickNode/Triton) |
| `SOLANA_PROGRAM_ID` | devnet program id | mainnet program id |
| Solana cluster | devnet | mainnet-beta |
| Relayer keypair | dev-funded `id.json` | dedicated, rotated, minimum-funded |
| `auto_stop_machines` | n/a (local) | false (keep hot) |
```

Now let me create the demo runbook (`.docs/05_demo_runbook.md`). Let me first check what the `/evaluate` endpoint expects exactly so the runbook commands are accurate.