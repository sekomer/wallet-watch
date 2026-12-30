# wallet-watch

A small always-on service that sends you a Telegram message when a wallet you watch sends or receives something on an EVM network.

I wanted a phone notification without running anything heavy, so this is one little Rust binary that fits on the cheapest hosting plan.

## How it works

Every round (once a minute by default) it asks each network what changed since the last block it checked:

- balances and nonces of your wallets catch the native coin
- `Transfer` events catch tokens

It alerts first and looks for the transaction second, so a slow or limited endpoint costs you the transaction link, not the alert. Between rounds it sleeps.

## Minimal on purpose

One thread (a few more for a moment when several phones ring), no async runtime, no database, nothing written to disk unless you turn on [saved state](#saved-state-optional), and almost no logs.

Measured in Docker on arm64, watching one wallet on each of four networks: about 5-6 MB of memory, close to zero CPU, and a 3.3 MB image.

## Telegram setup

1. Open [@BotFather](https://t.me/BotFather), send `/newbot` and follow the prompts. You get a bot token.
2. Open your new bot and press **Start**. A bot can't message you until you do.
3. Find your chat id. These commands keep the token out of your shell history and the process list:

   ```sh
   read -rs TOKEN    # paste the token, press Enter
   printf 'url = "https://api.telegram.org/bot%s/getUpdates"\n' "$TOKEN" | curl -s -K -
   unset TOKEN
   ```

   Look for `"chat":{"id":...}` in the reply. If the result is empty, send your bot a message and run it again.

## Phone alarm (optional)

A Telegram message may not wake you. With the free [Bark](https://github.com/Finb/Bark) app, a movement also rings your iPhone, even when it is muted.

1. Install Bark, open it and allow notifications, critical alerts included.
2. The app shows a test URL, `https://api.day.app/<key>/...`. Set `BARK_TOKEN` to the key alone.

It rings only for the native coin and for tokens listed in `TOKENS`: three times, 40 seconds apart. Unknown tokens and warnings never ring. At every start the phone gets an ordinary notification, and the start message says `phone alarm: connected` once the key is accepted, but that doesn't prove the alarm is heard. Try it once: open the test URL in a browser with `?level=critical&volume=10&call=1` added.

To ring several phones, list their keys, each with an optional label:

```sh
BARK_TOKEN='replace-with-key-1=Alice,replace-with-key-2=Bob'
```

They ring at the same time, and one that can't be reached is tried again without ringing the others. The start message then has a line for each phone, like `phone alarm (Alice): connected`. A phone without a label is called by its place, like `phone 2`. Anyone who has a key can ring that phone, so treat keys as secrets.

The push goes through Bark's server and Apple with a fixed text. It never contains an address, label, network or amount.

## Saved state (optional)

Without it, a start looks back about 5 minutes, so a movement during a longer stop goes unnoticed. Set `STATE_DIR` to a directory that survives restarts, and the last seen balances and nonces are kept there, in one small file per network. The next start compares with them, however long the stop was, and reports what changed, with the phone alarm if it is on.

Token transfers from the stop are read for about the last 6 hours, if an endpoint still has them. If some blocks are left out, a message says which. This matters for tokens that are not in `TOKENS`, and an old movement may come without its transaction link.

On Railway, attach a volume to the service with `/data` as its mount path, and set `STATE_DIR=/data` and `RAILWAY_RUN_UID=0`. Volumes belong to root, and the image runs as another user without the second variable. With Docker, add `--user 0 -v wallet-watch:/data -e STATE_DIR=/data`.

The start message says `saved state: on`, or `NOT working` with the reason. If it still says `nothing saved yet` after a redeploy, the directory did not survive. A file that is damaged or can't be written never stops the service: it tells you and goes on without it.

## Follow the money (optional)

With `FOLLOW=on`, a wallet that gets money from a watched wallet is watched too, and so is the one it pays next, up to 5 steps away. A message says `now following 0x...`, and the start message says how many wallets are on the list.

A followed wallet rings the phone only when something leaves it. What comes in is a silent message, since anyone can send something in.

It follows the native coin and the tokens in `TOKENS`, never an unknown token, because any contract can claim to have moved out of your wallet. When a watched wallet calls a contract, as in a swap or a withdrawal, the addresses named in the call are checked, and one that got something in that block is followed.

What is not followed, and a message says so:

- exchanges and other busy addresses (1000 transactions or more). A followed wallet that gets there is dropped
- contracts, which includes mixers, and bridges to other networks: the trail ends there
- coins that left without a transaction of the wallet itself, as from a contract wallet
- less than 0.001 of the coin, or less than 1 whole token
- more than 5 steps, or more than 50 wallets on a network
- a destination that no endpoint could show for 10 minutes

A message about where the money went comes after the one about the movement and never delays it. Followed wallets are read after yours, in the time in which the service would rest, so trouble with them doesn't touch your own.

Unknown tokens of followed wallets are not shown. A wallet that you add to `WATCH` later leaves the list. With `STATE_DIR` the list survives restarts, in a file of its own, `<network>.follow`; delete that file while the service is stopped to start over. Without it, a restart forgets the list.

Each network with followed wallets takes a few more requests per round: one for every 5 balances and nonces, plus two or three.

## Settings

Everything comes from environment variables. See [.env.example](.env.example).

| Variable | Required | Meaning |
| --- | --- | --- |
| `TELEGRAM_TOKEN` | yes | Bot token from BotFather |
| `TELEGRAM_CHAT_ID` | yes | Chat that receives the messages |
| `WATCH` | yes | `network:0xaddress` or `network:0xaddress=Label`, separated by commas or new lines |
| `TOKENS` | no | Known tokens as `network:0xcontract=SYMBOL:decimals`. Their balances are checked directly |
| `BARK_TOKEN` | no | Turns the phone alarm on. Device key from the Bark app as `key` or `key=Label`, several separated by commas or new lines |
| `STATE_DIR` | no | Directory for the saved state. It must exist and be writable. Not used by `--check` |
| `FOLLOW` | no | `on` also watches the wallets that get money from yours. Default `off` |
| `POLL_SECONDS` | no | Seconds between rounds. Default 60, minimum 10 |
| `NETWORK_<NAME>` | no | `COIN\|explorer url\|rpc1,rpc2`. Adds a network or replaces a built-in one |

Token transfers that are not listed in `TOKENS` arrive as silent notifications marked "unknown token", so airdrop spam doesn't buzz your phone.

## Running

Locally:

```sh
cp .env.example .env    # then fill it in
set -a; . ./.env; set +a
cargo run --release -- --check   # one round, prints balances and messages, sends nothing
cargo run --release
```

If a value contains spaces or `|`, quote it for the shell. Docker's `--env-file` takes quotes literally, so leave them out there.

With Docker:

```sh
docker build -t wallet-watch .
docker run -d --restart unless-stopped --env-file .env wallet-watch
```

On [Railway](https://railway.com):

1. Create a service from your copy of this repo. The `Dockerfile` is picked up automatically.
2. Add the variables in the service's **Variables** tab.
3. It is an always-on worker: no public domain, no port, no healthcheck. Keep one replica, or you get every message twice.

## Networks

It works with any EVM network. Many popular ones are built in, such as Ethereum, Base, Arbitrum and BNB Smart Chain, with free public endpoints: see [src/networks.rs](src/networks.rs) for their names.

Add another EVM network with a variable, then use its lowercase name in `WATCH`:

```sh
NETWORK_EXAMPLE='ETH|https://explorer.example.com|https://rpc1.example.com,https://rpc2.example.com'
WATCH='example:0x1111111111111111111111111111111111111111=Main'
```

## Known limits

- Movements are read about once per round, so about a minute late by default.
- A coin amount that arrives and leaves within one round and nets to zero shows up only through the nonce, and only if your wallet sent the outgoing transaction.
- ERC-1155 transfers are not covered.
- With `FOLLOW=on`, a receiver that a contract knows without being named in the call, or that is packed into a shorter form there, is not found. The message then says that the trail ends at the contract.
- A followed wallet that moves to `WATCH` is looked back for like any new one, so its moves during a stop longer than about 5 minutes are not reported.
- Without `STATE_DIR`, after a restart it looks back about 5 minutes (100 blocks on networks you add), less if the endpoint no longer serves that state. If reading it fails for another reason, it keeps trying for 10 minutes before it goes on without and tells you. Older movements from the downtime are not reported as transactions, and messages from the first round may repeat ones you already got, with the phone alarm if it is on.
- With `STATE_DIR`, a crash before Telegram accepted a message repeats that message and its alarm. Once it is accepted, rings that were still to come are lost with a restart.
- While Telegram can't be reached, the phone still rings for the first movement, but a network with an undelivered message is not read again until Telegram accepts it.
- Free public RPC endpoints can throttle or fail. It rotates between them and warns you if a network has had no working endpoint for 10 minutes.

## Development

Git hooks are managed by [lefthook](https://github.com/evilmartians/lefthook), with [gitleaks](https://github.com/gitleaks/gitleaks) scanning for secrets:

```sh
brew install lefthook gitleaks
lefthook install
```

Committing runs gitleaks, rejects `.env` files, and checks formatting and clippy. Pushing runs the tests.

```sh
cargo test --locked                # offline
cargo test --locked -- --ignored   # live tests against public endpoints
```

## License

[MIT](LICENSE)
