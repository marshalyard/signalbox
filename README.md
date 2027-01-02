# signalbox

Part of [marshalyard](https://github.com/marshalyard), a small modular serverless platform.

You tell signalbox what should exist, and it keeps the components matching that. `yard` is its command.

> **Status: being built.** Functions, subscriptions, routes and APIs work: `yard` pushes the code, what you declare here runs
> on roundhouse, pointsman sends it the events that match, and gatehouse the requests. `yard status` shows how the components are, `yard usage` what a tenant used, and `yard logs` what its functions printed. Destinations outside and quotas are missing. The [design](https://marshalyard.github.io/docs/design/signalbox.html)
> covers the whole.

## Set it up

[trainset](https://github.com/marshalyard/trainset) installs signalbox and connects roundhouse to it, and its README
shows how to [run `yard` there](https://github.com/marshalyard/trainset#declare-functions). To set it up by hand:

The image is `ghcr.io/marshalyard/signalbox`, with `yard` in it as well.

1. signalbox needs [stationmaster](https://github.com/marshalyard/stationmaster): set `stationmaster` in its file, start
   it, and register the key that it prints as a `Component`.
2. Give [roundhouse](https://github.com/marshalyard/roundhouse#with-signalbox),
   [pointsman](https://github.com/marshalyard/pointsman#with-signalbox) and, if you have it,
   [gatehouse](https://github.com/marshalyard/gatehouse#with-signalbox) a `signalbox:` section with that key.
3. Set `roundhouse` in signalbox's file to where pointsman reaches it.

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
- **A function can be a container,** if [roundhouse has a
  turntable](https://github.com/marshalyard/roundhouse#functions-in-containers):

  ```yaml
  kind: Function
  tenant: shop
  name: api
  runtime: container
  code: api:v1                                # after `docker push localhost:8070/shop/api:v1`
  allow_http: ["https://api.example.com"]     # all that it can call
  container: { port: 8080 }                   # also per_instance, start_timeout, max_waiting, idle_after, command
  ```

- **After restoring a backup** run `signalbox restored <config.yaml>`. Components then change nothing until an operator
  sends `POST /v1/component/roundhouse/accept`.

## Subscriptions

A subscription says which events a function gets:

```yaml
kind: Subscription
tenant: shop
name: orders-to-resize
match: { type: "order.*", source: "/shop" }   # or a list: an event that fits several is delivered once
to: resize                                    # a function of the same tenant
retry: { max_attempts: 10 }                   # also concurrency, timeout and dead_letter_max_size
```

- **One file can declare both,** in any order. pointsman hears of a subscription once roundhouse has the function, so
  no event goes to a function that is not there. When a subscription moves to another function, the old one gets the
  events until the new one is ready.
- **Delete the subscription before its function.** `yard delete subscription/…` delivers what waits first, and a
  function that one delivers to cannot be deleted.
- **Making one takes two permissions:** `pointsman:PutSubscription` on it, and `roundhouse:CallFunction` on the
  function.

## Routes

A route gives a function an address, on a host that an operator gave to the tenant:

```yaml
kind: Host                                    # applied by an operator, in a file of its own
name: shop.example
tenant: shop
```

```yaml
kind: Route
tenant: shop
name: orders
host: shop.example
path: /orders/*
to: orders-api                                # a function of the same tenant
access: stationmaster                         # or public, function, or an authorizer
```

- **For a webhook,** write `event: { type: order.received }` in place of `to`. The client gets `202` at once, and
  [subscriptions](#subscriptions) get the event. Nothing checks that there is one: without, the client gets `502`.
- **The other fields** are those of [gatehouse](https://github.com/marshalyard/gatehouse#use), which also says what is
  wrong with them. A route that it refuses stays as it was, and nothing else waits for that.
- **gatehouse hears of a route once roundhouse has its functions,** the authorizer included. They and the host cannot be
  deleted before the route.
- **Making one takes** `gatehouse:PutRoute` on it and `roundhouse:CallFunction` on each of its functions, and
  `gatehouse:OpenRoute` unless `access` is `stationmaster`. With `event` it takes `pointsman:SendEvent` for events of
  this type from `/gatehouse/<tenant>/<route>`. A host takes `gatehouse:PutHost`.

## Health

```
$ yard status
component       health      for      version
roundhouse      ready       2 h      0.13.0
pointsman       unknown     3 min    -         is not connected
stationmaster   ready       2 h      -
goodshed        not ready   1 min    -         the disk is full
```

- **roundhouse and pointsman say it themselves,** with what they report over their connection, since roundhouse 0.13
  and pointsman 0.9. An older one shows as `does not say how it is`. One that has been silent for 45 s is `unknown`, not down, as only the
  connection is known to be lost.
- **stationmaster, goodshed and logbook are asked** for their `/readyz` every 15 s, at `stationmaster.url`, `goodshed`
  and `logbook` in the config. logbook is listed only if the config says where it is. Their version is not shown.
- `for` counts since signalbox saw the state change, and starts again when signalbox does.
- It takes `signalbox:ReadComponent`, which is for operators. `yard status` fails unless every component is ready.

## Usage

```
$ yard usage --tenant shop --since 30d
function/resize           1204 calls, 3 failed, 0 throttled, 41 s of run time
subscription/orders       1198 delivered, 5 failed attempts, 0 dead-lettered
events received           1210
```

- **roundhouse and pointsman count** and send their totals with their reports.
- **Counted once.** A total that is sent again adds nothing, also after a restart. What a component used in the last
  15 s before a crash is lost, so this is not for billing.
- Sums are kept for each day in UTC, for 90 days. `--since` is from `1d`, which is today, to `90d`; the default is `7d`.
- It takes `signalbox:ReadUsage` on `signalbox:<tenant>:usage`, which `admin`, `developer` and `viewer` cover.

## Logs

```
$ yard logs function/resize --tenant shop --since 10m
15:04:05.123  9f2c  resized 3 images
15:04:07.801  a01b  error: stopped after 30 s
```

- **yard asks [logbook](https://github.com/marshalyard/logbook) itself,** at `LOGBOOK_URL`, not through signalbox, so
  logs can be read while signalbox is down.
- Without a name it shows the lines of the whole tenant, each with what wrote it. Times are in UTC.
- `--since`, `--until`, `--text`, `--level`, `--call`, `--trace`, `--event` and `--limit` narrow them. Without
  `--since` it is the last hour, and without `--limit` the newest 200.
- `--follow` goes on with each line as it is written, until you stop it. A lost connection is made again, and it
  goes on after the last line it has. It ends if you are refused.
- It takes `logbook:SearchLines` on each function, which `admin` and `developer` cover. It says so if there are lines
  that you may not read.
- `yard logs --installation` shows what the components say themselves, such as that pointsman cannot delete old
  segments, and `yard logs --installation component/pointsman` those of one. It takes an operator.

```sh
yard logs delete function/resize --tenant shop --since 10m --until 0s
```

**Deleting** removes the lines of one function between two times, such as ones with a password in them. Both times have
to be said, `--until 0s` is now, and nothing brings the lines back. It takes `logbook:DeleteLines`, which operators and
admins have. Change the password too, as someone may have read it.

With `logbook:` in the config, what signalbox itself says on standard error goes there too, about
`stationmaster::component/signalbox`.
## APIs

An API is many routes at once, from an OpenAPI 3.1 document that says for each operation which function it calls, as
[gatehouse](https://github.com/marshalyard/gatehouse#from-an-openapi-document) explains:

```yaml
kind: Api
tenant: shop
name: catalog
host: shop.example
path: /catalog                                # in front of the document's paths
spec: ./catalog.yaml                          # next to this file; `yard` sends what is in it
publish: /openapi.json                        # gives the document to anyone; leave it out if not wanted
```

- **It is right or wrong as a whole,** and a version that gatehouse refuses leaves the one before as it was.
- **It waits for its functions and takes the same permissions as a route,** for all of its operations together:
  `gatehouse:OpenRoute` as soon as one is not `access: stationmaster`, or with `publish`.
- **Lists and the record of changes** show only how long a document is. `yard get api/<name>` shows all of it.

## Limits for now

Let only people whom you trust create functions:

- **`allow_http` can name any address,** also one inside your own network.

## A deleted tenant

When stationmaster says that a tenant was deleted, signalbox removes its routes, APIs and hosts, its subscriptions, then its
functions, and then what was counted of it. It refuses to create anything in that tenant from then on. The record of who changed what stays.

## API

As the [conventions](https://marshalyard.github.io/docs/architecture/api.html) say: `function`, `subscription`, `route` and `api`
in a tenant, `host` for operators, `changes` and `usage?days=` of a tenant, and `component` for operators, whose `status.health` holds `state`, `reason`, `version`
and `for_seconds`. `DELETE` answers `202`, and what is deleted is `draining`
until its component has let go of it: roundhouse of a function, pointsman of a subscription, gatehouse of a
route, an API or a host.

| State | Meaning |
|---|---|
| `pending` | its component has not taken it yet; `reason` says why, such as `waits for function/resize` |
| `live` | its component has it |
| `refused` | its component refused it, and goes on with what it had |
| `draining` | deleted, and its component has not let go of it yet |
| `unknown` | its component is not connected; `last` is what it was, `since` when that was first known |
