# Offline evaluation and blind votes

## Sub-features

Positive, negative/refusal checks

- `her-cli eval`

- `GET /api/eval/ab`

- `POST /api/eval/ab/reveal`
- `POST /api/eval/ab/session`
- `POST /api/eval/ab/vote`

## How to get to it (user POV)

Open blind evaluation and compare two synthetic responses.

## Driving it with HTTP and her-cli

`her-cli eval ab list --runtime-root R --json`

Run `her-cli eval ab create --runtime-root R --prompt question --a first --b second --seed 7 --json`. Compare `eval ab list` with the HTTP session. Vote by `sessionId` and `vote`, reveal the same ID and compare `eval ab reveal --session ID --runtime-root R --json`. Reverse the surfaces using `prompt`, `candidateAOutput`, `candidateBOutput` and `eval ab vote --session ID --vote tie --runtime-root R`.

## Gotchas

Check invalid vote refusal. Run `eval gauntlet --runtime-root R --input FILE --source-kind synthetic --json`, repeat `eval sweep --runtime-root R --sweep all --seed 7 --json` and inspect `eval shadow --synthetic-score-checks --json`. For paired shadow supply synthetic history, gold labels and fixture embeddings. Keep endpoints loopback only.
