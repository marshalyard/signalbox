# signalbox

Part of [marshalyard](https://github.com/marshalyard), a small modular serverless platform.

You tell signalbox what should exist, and it keeps the components matching that. `yard` is its command.

> **Status: being built.** Functions work: `yard` pushes their code, and what you declare here runs on roundhouse.
> Subscriptions, destinations, quotas and usage are missing. The [design](https://marshalyard.github.io/docs/design/signalbox.html)
> covers the whole.

## Set it up

[trainset](https://github.com/marshalyard/trainset) installs signalbox and connects roundhouse to it, and its README
shows how to [run `yard` there](https://github.com/marshalyard/trainset#declare-functions). To set it up by hand:

The image is `ghcr.io/marshalyard/signalbox`, with `yard` in it as well.

1. signalbox needs [stationmaster](https://github.com/marshalyard/stationmaster): set `stationmaster` in its file, start
   it, and register the key that it prints as a `Component`.
2. Give [roundhouse](https://github.com/marshalyard/roundhouse#with-signalbox) a `signalbox:` section with that key.

## Use it

```sh
signalbox run signalbox.example.yaml      # every setting is explained there
export STATIONMASTER_ACCOUNT=stationmaster:shop:account/mira STATIONMASTER_KEY=mira.key
yard apply -f shop.yaml                   # pushes the code, then waits up to a minute, and fails if not all is live
yard get function --tenant shop
yard delete function/resize --tenant shop
```

```yaml
kind: Function
tenant: shop
name: resize
runtime: wasm
code: ./resize.wasm                       # or resize:v1, or resize@sha256:4b1d… with all 64 digits
timeout: 3s
env: { API_KEY: "${API_KEY}" }
```

- **`code` can be a file,** found next to the YAML file. `yard` pushes it to the repository `<tenant>/<name>` of
  [goodshed](https://github.com/marshalyard/goodshed), and only what is not there yet. A tag is looked up there, so
  that the function keeps running the same code when the tag moves. Both take `goodshed:PullImage`, and a push also
  `goodshed:PushImage`, on the repository. goodshed is at `GOODSHED_URL`, by default `http://localhost:8070`.
- **`${API_KEY}` stays a name.** roundhouse fills it in from its own environment, with the tenant in front: in tenant
  `shop` it reads `TENANT_SHOP__API_KEY`, and in `my-shop` `TENANT_MY_SHOP__API_KEY`. So a tenant gets only what was
  set for it. A name cannot hold `__` or start with `_`. Any other value is stored as it is and shown to whoever may
  read the function, so do not write a secret here.
- **After restoring a backup** run `signalbox restored <config.yaml>`. Components then change nothing until an operator
  sends `POST /v1/component/roundhouse/accept`.

## Limits for now

Let only people whom you trust create functions:

- **`allow_http` can name any address,** also one inside your own network.
- **The functions of a deleted tenant stay.** A new tenant with the same name gets them.

## API

As the [conventions](https://marshalyard.github.io/docs/architecture/api.html) say: `function` in a tenant, `changes` of
a tenant, and `component` for operators. `DELETE` answers `202`, and the function is `draining` until roundhouse has let
go of it.

| State | Meaning |
|---|---|
| `pending` | roundhouse has not taken it yet; `reason` says why |
| `live` | roundhouse has it |
| `refused` | roundhouse refused it, and goes on with what it had |
| `draining` | deleted, and roundhouse has not let go of it yet |
| `unknown` | roundhouse is not connected; `last` is what it was, `since` when that was first known |
