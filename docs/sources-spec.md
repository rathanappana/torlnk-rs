# torlink → Rust: SEARCH SOURCES porting spec

Source of truth: `/home/rathan/Personal/torlink/src` (TS). Everything below is copied or derived line-by-line.
Conventions: "JS `Number(x) || 0`" means: parse as JS number (empty string → 0, non-numeric → NaN → 0).
`encodeURIComponent` (EURI) leaves `A-Z a-z 0-9 - _ . ! ~ * ' ( )` unescaped, everything else UTF-8 percent-encoded (space → `%20`).
`URLSearchParams` (USP) encoding = application/x-www-form-urlencoded: leaves `A-Z a-z 0-9 * - . _`, space → `+`, everything else percent-encoded. **These two differ; keep which one each source uses.**

---------------------------------------------------------------------------------------------------
## 0. Shared types (`sources/types.ts`)

```text
BuiltInSourceId = "fitgirl" | "yts" | "eztv" | "nyaa" | "subsplease" | "tpb-movies" | "tpb-tv" | "bittorrented"
SourceId        = BuiltInSourceId | any String   (custom indexers: "custom:<slug>")
CUSTOM_SOURCE_PREFIX = "custom:"
LINK_KEY             = "link:"     // infoHash prefix for a row known only by its .torrent URL
SourceGroup = "Games" | "Movies" | "TV" | "Anime"
```

TorrentResult (JSON field names are camelCase exactly as below; optional = omitted from JSON when None):
| field | type | notes |
|---|---|---|
| infoHash | string | lowercase 40-hex normally; `"link:" + 16 hex` for link-only feed rows |
| name | string | |
| sizeBytes | number | 0 = unknown |
| seeders | number | |
| leechers | number | |
| numFiles? | number | |
| source | SourceId | |
| magnet | string | may be `""` for link-only rows |
| added? | number | unix **seconds**; may be fractional (see parseUnixSeconds) |
| healthKnown? | bool | per-row override of source.reportsHealth (feeds only) |
| link? | string | .torrent URL; may contain user keys, never shown in TUI (but IS printed in search JSON) |

Source: `{ id, label, groups?: SourceGroup[], homepage, reportsHealth: bool, search(query, {signal}) -> Vec<TorrentResult> }`.
`reportsHealth=false` ⇒ seeders 0 means "unknown", not dead.

---------------------------------------------------------------------------------------------------
## 1. HTTP layer (`util/net.ts`)

```text
USER_AGENT = "torlink (+https://www.npmjs.com/package/torlnk)"
RETRY_STATUS = {408, 425, 429, 500, 502, 503, 504}
DEFAULT_RETRIES = 5, DEFAULT_BASE_MS = 500, DEFAULT_CAP_MS = 20000
```
Every source request sends header `User-Agent: USER_AGENT` (bittorrented also `Accept: application/json`). No other headers. **No per-request timeout** on built-in sources (only the global search deadline, §12, and the cancel signal). Redirects: default follow (except readTorrentLink: manual).

`fetchResilient(url, {retries=5, baseMs=500, capMs=20000, signal, ...init})`:
```
for attempt in 0..=retries:
  if signal aborted: throw HttpError(0,"aborted")
  res = fetch(url)
    on network error: if abort error or signal aborted -> rethrow
                      lastError = e; if attempt < retries { sleep(backoffDelay(attempt)); continue } else throw e
  if res.status not in RETRY_STATUS: return res        // 2xx AND non-retry 4xx (403/404) returned to caller
  drain/cancel body
  server = lower(header "server") or ""
  if status==503 && (server contains "ddos-guard" || "cloudflare"):
      throw HttpError(503, "Request to {url} blocked by {server} (HTTP 503).")
  if attempt >= retries: throw HttpError(status, "Request to {url} failed after {retries} retries (HTTP {status}).")
  retryAfterMs = parseRetryAfter(header "retry-after")
  if retryAfterMs defined && retryAfterMs > capMs:
      throw HttpError(status, "Request to {url} was told to retry in {ceil(retryAfterMs/1000)}s (HTTP {status}).")
  sleep(backoffDelay(attempt, baseMs, capMs, retryAfterMs))   // sleep wakes early on abort
throw lastError or HttpError(0,"fetchResilient exhausted without a response")
```
`parseRetryAfter(v)`: trim; `/^\d+$/` → n*1000; else HTTP-date → max(0, date-now); else None.
`backoffDelay(attempt, base, cap, retryAfter?, rand)`: `exp = min(cap, base * 2^attempt)`; `j = floor(rand()*exp)`; `retryAfter ? max(j, retryAfter) : j`.
`HttpError{status, message}`; default message `"HTTP {status}"`. status 0 = no response.
`readCapped(res, max)`: stream body; if cumulative bytes > max → cancel, return None; else bytes.

Retries per call site: yts 1, tpb 1, bittorrented 1, feed(custom) 1, eztv page1 1 / other pages 0, nyaa **5 (default)**, subsplease **5**, wordpress rss page 1 **5**, rss deeper pages 2.

### Helpers (`util/format.ts`)
```ts
const SIZE_UNITS = { B:1, KIB:1024, MIB:1024**2, GIB:1024**3, TIB:1024**4, KB:1000, MB:1e6, GB:1e9, TB:1e12 };
parseSize(s): m = s.match(/([\d.]+)\s*([KMGT]?I?B)/i); if !m -> 0; Math.round(parseFloat(m[1]) * (SIZE_UNITS[m[2].toUpperCase()] ?? 1))
parseUnixSeconds(value?): if !value -> None; ms = new Date(value).getTime(); finite ? ms/1000 : None   // NOT floored
```
Rust date parse should accept what JS `new Date()` accepts in practice: RFC 2822 (`Tue, 30 Jun 2026 00:00:00 +0000`, `-0000`), RFC 3339/ISO (`2026-12-03T20:33:27+00:00`), and SubsPlease `release_date` (format like `"Sun, 22 Dec 2024 17:31:02 +0000"` with tz=UTC; also try `%Y-%m-%d %H:%M:%S` as UTC). Unparseable → None.
`cleanText(s)`: NFC; drop "junk" code points (controls, U+FFFD, 200B–200F, 2028–202E, 2060, FEFF, 200D, FE0F, 20E3, 2600–27BF, 2B00–2BFF, 1F000–1FFFF); collapse `\s+`→" "; trim; empty → `"Untitled"`.
`truncate(s,max)`: max<=1 → s[..max]; len<=max → s; else s[..max-1]+"…" (UTF-16 units in JS; use chars).

---------------------------------------------------------------------------------------------------
## 2. Magnet (`sources/magnet.ts`) — DEFAULT TRACKERS (verbatim, in order)

```ts
const TRACKERS = [
  "udp://tracker.opentrackr.org:1337/announce",
  "udp://open.demonii.com:1337/announce",
  "udp://tracker.openbittorrent.com:6969/announce",
  "udp://tracker.torrent.eu.org:451/announce",
  "udp://exodus.desync.com:6969/announce",
  "udp://open.stealth.si:80/announce",
  "udp://tracker.dler.org:6969/announce",
  "http://tracker.opentrackr.org:1337/announce",
  "http://tracker.openbittorrent.com:80/announce",
  "http://tracker.dler.org:6969/announce",
  "https://tracker.tamersunion.org:443/announce",
];
```

`buildMagnet(infoHash, name, extraTrackers=[], fallback=TRACKERS)`:
```
dn = EURI(name)
trackers = extraTrackers ++ fallback, keep t where trim(t) non-empty and trim(t) not seen (dedupe on trimmed, but emit ORIGINAL t)
return "magnet:?xt=urn:btih:" + infoHash + "&dn=" + dn + concat("&tr=" + EURI(t))
```
e.g. `buildMagnet("abc123","My Movie 2024")` contains `dn=My%20Movie%202024`, and `&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce`.

```ts
const MAGNET_RE = /xt=urn:btih:([a-f0-9]{40}|[a-z2-7]{32})/i;   // unanchored, first match
const BASE32 = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
const INFOHASH_RE = /^([a-f0-9]{40}|[a-z2-7]{32})$/i;            // isInfoHash(input.trim())
```
- `base32ToHex(b32)`: standard RFC4648 base32 decode (uppercase), emit hex; return only if result is 40 hex chars, else None. Invalid char → None.
- `normalizeInfoHash(raw)`: `len==32 ? (base32ToHex(raw) ?? lower(raw)) : lower(raw)`.
  Test: `MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43U` → `6162636465666768696a6b6c6d6e6f7071727374`.
- `parseMagnet(input)`: `s=trim`; must match `/^magnet:\?/i` else None; MAGNET_RE else None; `infoHash = normalize(m1)`; `name = URL(s).searchParams.get("dn")` (form-decoded, `+`→space) if non-empty else infoHash; returns `{infoHash, name, magnet: s}` (magnet = trimmed input verbatim).
  Tests: `magnet:?xt=urn:btih:abcdef0123456789abcdef0123456789abcdef01&dn=Cool+Movie` → name `Cool Movie`; `"prefix magnet:?..."` → None; `btih:tooshort` → None.
- `parseInput(input)`: parseMagnet, else if isInfoHash → `{infoHash: normalize, name: infoHash, magnet: buildMagnet(h,h)}`, else None.
- `trackersOf(magnet)`: must start `/^magnet:\?/i` else None; `URL(s).searchParams.getAll("tr")` trimmed, non-empty.
- `mergeMagnetTrackers(primary, others)`: own=trackersOf(primary) (None → return primary); for each other's trackers not in seen, append; if none extra → primary unchanged (byte for byte), else `trim(primary) + concat("&tr="+EURI(t))`.

---------------------------------------------------------------------------------------------------
## 3. Registry (`sources/registry.ts`) & categories

BUILT_IN order (this is "all" order and JSON `sources` key order):
`fitgirl, yts, tpb-movies, eztv, tpb-tv, nyaa, subsplease, bittorrented`, then custom indexers in config order.
DEFAULT_SOURCE = first (fitgirl). `getSource(id)` → match or DEFAULT_SOURCE.
GROUP_ORDER = `["Games","Movies","TV","Anime"]`; `sourcesByGroup()` = for each group, sources whose groups contain it (registry order), drop empty groups.

| id | label | groups | homepage | reportsHealth |
|---|---|---|---|---|
| fitgirl | FitGirl | Games | https://fitgirl-repacks.site | false |
| yts | YTS | Movies | https://yts.mx | true |
| tpb-movies | TPB | Movies | https://thepiratebay.org | true |
| eztv | EZTV | TV | https://eztvx.to | true |
| tpb-tv | TPB | TV | https://thepiratebay.org | true |
| nyaa | Nyaa | Anime | https://nyaa.si | true |
| subsplease | SubsPlease | Anime | https://subsplease.org | false |
| bittorrented | BitTorrented | Movies, TV | https://bittorrented.com | true |
| custom:<slug> | user name | from config (may be none → All only) | URL origin | false (per-row healthKnown) |

CLI category → group: `games→Games, movies→Movies, tv→TV, anime→Anime`; no category = `"all"` = every source.
Resulting sets: games=[fitgirl]; movies=[yts,tpb-movies,bittorrented]; tv=[eztv,tpb-tv,bittorrented]; anime=[nyaa,subsplease] (+ customs with that group).

All sources call `query.trim()` first; empty query = "browse/latest" mode.

---------------------------------------------------------------------------------------------------
## 4. YTS (`sources/yts.ts`)

- HOSTS (fallback order): `["yts.mx", "yts.am", "yts.rs"]`
- URL: `https://{host}/api/v2/list_movies.json?{USP}`; params in this order: `limit=50`, then `query_term=<q>` if q non-empty else `sort_by=date_added`.
  e.g. `https://yts.mx/api/v2/list_movies.json?limit=50&query_term=dune+part+two`
- retries 1 per host. For each host: if res.ok → parse JSON, return. Non-ok → lastError = HttpError(status, `YTS returned {status}`), try next. Exception → if cancelled rethrow; else lastError, next host. After all: throw lastError (or HttpError(0,"YTS unreachable")).
- JSON: `{ data?: { movies?: [ { title_long?, title?, date_uploaded_unix?, torrents?: [ {hash?, quality?, type?, size_bytes?, seeds?, peers?} ] } ] } }`
- Mapping: for each movie, `base = title_long || title || "Unknown"`; for each torrent with non-empty hash:
  ```
  infoHash = lower(hash)
  tag = [quality, type].filter(truthy).join(" ")
  name = tag ? `${base} [${tag}]` : base
  { infoHash, name, sizeBytes: size_bytes ?? 0, seeders: seeds ?? 0, leechers: peers ?? 0,
    source:"yts", magnet: buildMagnet(infoHash, name), added: date_uploaded_unix }   // added omitted if absent
  ```
- Fixture (synthetic, no TS test): `{"data":{"movies":[{"title_long":"Dune (2021)","date_uploaded_unix":1634000000,"torrents":[{"hash":"ABCDEF0123456789ABCDEF0123456789ABCDEF01","quality":"1080p","type":"bluray","size_bytes":2147483648,"seeds":100,"peers":20}]}]}}` → name `Dune (2021) [1080p bluray]`, infoHash lowercased.

---------------------------------------------------------------------------------------------------
## 5. The Pirate Bay via apibay (`sources/piratebay.ts`) — two sources

```ts
const API = "https://apibay.org";
const MOVIE_CATS = new Set([201, 202, 207, 209]);
const TV_CATS = new Set([205, 208]);
const TOP_MOVIES = `${API}/precompiled/data_top100_207.json`;
const TOP_TV = `${API}/precompiled/data_top100_208.json`;
const ZERO_HASH = "0000000000000000000000000000000000000000";
```
- Query q non-empty: GET `https://apibay.org/q.php?q={EURI(q)}`. If response is the **sentinel** (array len==1 && items[0].id=="0") → GET `https://apibay.org/q.php?q={EURI(q)}&cat=0` and use that (once; no further retry).
  Then keep only items with `Number(category)` in the source's cat set.
- Query empty: GET TOP_MOVIES / TOP_TV (no category filter, no sentinel retry).
- retries 1; non-ok → HttpError(status, `Pirate Bay returned {status}`). JSON not an array → [].
- Item: all string fields `{id, name, info_hash, seeders, leechers, num_files, size, added, category}`.
- toResult: `infoHash = lower(info_hash ?? "")`; drop if empty || == ZERO_HASH || id=="0".
  ```
  name = name || "Unknown"; nf = Number(num_files)
  { infoHash, name, sizeBytes: Number(size)||0, seeders: Number(seeders)||0, leechers: Number(leechers)||0,
    numFiles: finite(nf)&&nf>0 ? nf : omitted, source, magnet: buildMagnet(infoHash,name),
    added: Number(added) || omitted }
  ```
- Fixtures (from piratebay.test.ts):
  ```json
  {"id":"0","name":"No results returned","info_hash":"0000000000000000000000000000000000000000","category":"0"}
  {"id":"1","name":"Dune Part Two 2024 1080p","info_hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","seeders":"12","leechers":"3","size":"4000","num_files":"2","added":"1700000000","category":"207"}
  ```
  Tests: sentinel then row → 2 requests: `https://apibay.org/q.php?q=metallica`, `https://apibay.org/q.php?q=metallica&cat=0`; real rows → 1 request; both sentinel → [] after 2 requests; browse `""` → 1 request to URL containing `/precompiled/`.

---------------------------------------------------------------------------------------------------
## 6. EZTV (`sources/eztv.ts`)

```ts
const API = "https://eztvx.to/api/get-torrents";
const PAGE_LIMIT = 100;   // above 100 the API quietly answers with 30
const INDEX_PAGES = 10;
const MAX_SHOWS = 2;
const MAX_RESULTS = 100;
const INDEX_TTL_MS = 5 * 60 * 1000;
```
API has no text search (only limit, page, imdb_id). Strategy:
- `fetchPage(params, retries)`: GET `{API}?{USP}` with `limit=100` first then given params (e.g. `?limit=100&page=1`, `?limit=100&page=1&imdb_id=123`). Non-ok → HttpError(status, `EZTV returned {status}`). JSON `{torrents?: [...]}` → torrents ?? [].
- Empty query: `toResults(fetchPage({page:"1"}, retries 1))` (no sort, no cap).
- Non-empty:
  1. `tokens = lower(q).split(/\s+/).filter(nonEmpty)`
  2. `recent = recentIndex()`: module-global cache `{at, rows}` valid for 5 min (shared across queries). Otherwise fetch pages 1..=10 concurrently; page 1 retries 1 and its error propagates; pages 2..10 retries 0 and errors → []. rows = concat in page order.
  3. `hits = recent.filter(matches)`; `matches(t)` = every token is substring of `lower(title ?? "" + " " + filename ?? "")`.
  4. `showIds`: from hits in order, `trim(imdb_id ?? "")`, skip empty/"0"/dupe, stop at 2.
  5. For each id concurrently: `fetchPage({page:"1", imdb_id}, retries 0)`, errors → [].
  6. `rows = hits ++ catalogues.flat().filter(matches)`; `toResults(rows)` then **stable sort by seeders desc**, take first 100.
- Row JSON: `{title?, filename?, hash?, magnet_url?, imdb_id?, seeds?, peers?, size_bytes?: string|number, date_released_unix?}`
- toResult:
  ```
  hash = lower(hash ?? ""); name = title || filename || hash
  magnet = magnet_url || (hash ? buildMagnet(hash, name) : "")
  if !magnet || !hash -> drop
  { infoHash: hash, name, sizeBytes: Number(size_bytes ?? 0) || 0, seeders: seeds ?? 0, leechers: peers ?? 0,
    source:"eztv", magnet, added: date_released_unix }
  ```
  NOTE: EZTV keeps the API's own magnet_url verbatim (carries its own trackers).
- toResults: dedupe by infoHash, keep first.
- Fixture (eztv.test.ts `row()`):
  ```json
  {"title":"Judy Justice S04E79 1080p WEB h264","hash":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","magnet_url":"magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&dn=Judy%20Justice%20S04E79%201080p%20WEB%20h264","imdb_id":"111","seeds":10,"peers":1,"size_bytes":"1000","date_released_unix":1700000000}
  ```
  Response wrapper: `{"torrents":[...]}`. Empty query → exactly 1 request, URL contains `page=1`, no `imdb_id`.

---------------------------------------------------------------------------------------------------
## 7. Nyaa (`sources/nyaa.ts`)

- URL: `https://nyaa.si/?{USP}` with params in order `page=rss, q=<trimmed query>, c=0_0, f=0` → e.g. `https://nyaa.si/?page=rss&q=frieren+1080p&c=0_0&f=0` (q present even if empty: `q=`).
- retries default (5). Non-ok → HttpError(status, `Nyaa returned {status}`). Body as text (RSS XML).
- Items: `xml.split("<item>").slice(1)` (each chunk = rest after `<item>`).
- Tag extractor (verbatim, `name` is literal incl. colon e.g. `nyaa:infoHash`):
  ```ts
  item.match(new RegExp(`<${name}>(?:<!\\[CDATA\\[)?(.*?)(?:\\]\\]>)?</${name}>`, "s"))?.[1]?.trim() ?? ""
  ```
  i.e. regex `<NAME>(?:<!\[CDATA\[)?(.*?)(?:\]\]>)?</NAME>` with dot-matches-newline; first match; trim.
- Mapping:
  ```
  infoHash = lower(tag("nyaa:infoHash")); name = unescapeEntities(tag("title"))   // unescapeEntities from §10
  if !infoHash || !name -> skip
  seeders = Number(tag("nyaa:seeders")); leechers = Number(tag("nyaa:leechers"))   // Number("")==0, NaN->0
  { infoHash, name, sizeBytes: parseSize(tag("nyaa:size")), seeders: finite?seeders:0, leechers: finite?leechers:0,
    source:"nyaa", magnet: buildMagnet(infoHash,name), added: parseUnixSeconds(tag("pubDate")) }
  ```
- Fixture (synthetic, real Nyaa RSS shape):
  ```xml
  <item><title>[SubsPlease] Sousou no Frieren - 01 (1080p) [ABCD1234].mkv</title><link>https://nyaa.si/download/1.torrent</link><pubDate>Fri, 29 Sep 2023 16:03:17 -0000</pubDate><nyaa:seeders>1234</nyaa:seeders><nyaa:leechers>12</nyaa:leechers><nyaa:downloads>50000</nyaa:downloads><nyaa:infoHash>0123456789abcdef0123456789abcdef01234567</nyaa:infoHash><nyaa:size>1.4 GiB</nyaa:size></item>
  ```
  → sizeBytes = round(1.4*1024^3) = 1503238554, added = 1696003397.

---------------------------------------------------------------------------------------------------
## 8. SubsPlease (`sources/subsplease.ts`)

- URL: `https://subsplease.org/api/?{USP}`: `tz=UTC`, then q ? `f=search&s=<q>` : `f=latest`. e.g. `https://subsplease.org/api/?tz=UTC&f=search&s=frieren`, `https://subsplease.org/api/?tz=UTC&f=latest`.
- retries default 5. Non-ok → HttpError(status, `SubsPlease returned {status}`).
- JSON: object map `{ "<key>": {show?, episode?, release_date?, downloads?: [{res?, magnet?}]} }`. If null or an **array** (API returns `[]` for no results) → [].
- `RES_PREFERENCE = ["1080", "720", "480"]`; pickBest: first download with res==pref && magnet (in pref order), else first with magnet.
- Mapping per entry (object value iteration order):
  ```
  dl = pickBest(downloads ?? []); if !dl.magnet -> skip
  parsed = parseMagnet(dl.magnet); if None -> skip
  show = show ?? "Unknown"; ep = episode ? ` - ${episode}` : ""
  size = dl.magnet.match(/[?&]xl=(\d+)/) -> Number or 0
  { infoHash: parsed.infoHash, name: `${show}${ep} [${dl.res ?? "?"}p]`, sizeBytes: size, seeders:0, leechers:0,
    source:"subsplease", magnet: parsed.magnet, added: parseUnixSeconds(release_date) }
  ```
- reportsHealth false.
- Fixture (synthetic):
  ```json
  {"Sousou no Frieren - 28":{"show":"Sousou no Frieren","episode":"28","release_date":"Fri, 22 Mar 2024 16:00:00 +0000","downloads":[{"res":"720","magnet":"magnet:?xt=urn:btih:BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB&dn=x&xl=700000000"},{"res":"1080","magnet":"magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA&dn=y&xl=1400000000"}]}}
  ```
  → name `Sousou no Frieren - 28 [1080p]`, infoHash `a`*40, sizeBytes 1400000000.

---------------------------------------------------------------------------------------------------
## 9. BitTorrented (`sources/bittorrented.ts`)

- `BASE = "https://bittorrented.com"`, `MIN_QUERY = 3`: if `trim(q).len < 3` → return [] with no request (so empty browse = []).
- URL: `https://bittorrented.com/api/search/torrents?{USP}` params in order `q, type=video, limit=50, sortBy=seeders, sortOrder=desc`.
- Headers: `User-Agent`, `Accept: application/json`. retries 1. Non-ok → HttpError(status, `BitTorrented returned {status}`).
- JSON: `{ results?: [ {torrent_infohash?, torrent_name?, torrent_total_size?, torrent_seeders?: number|null, torrent_leechers?: number|null, torrent_file_count?, torrent_created_at?: ISO string} ] }`
- mapBittorrentedResults (pure, test it):
  ```
  infoHash = lower(torrent_infohash); must match /^[a-f0-9]{40}$/ else drop
  name = torrent_name || infoHash
  { infoHash, name, sizeBytes: torrent_total_size ?? 0, seeders: torrent_seeders ?? 0 (null->0), leechers: torrent_leechers ?? 0,
    numFiles: torrent_file_count (omit if absent), source: id, magnet: buildMagnet(infoHash,name),
    added: floor(Date.parse(created_at)/1000) or omitted if absent/unparseable }
  ```
- Fixture (bittorrented.test.ts):
  ```json
  {"torrent_infohash":"4E60BE2D0B87C93EA6FC20D123D74BF9E9379999","torrent_name":"Old School (2003)","torrent_total_size":733698385,"torrent_seeders":41,"torrent_leechers":5,"torrent_file_count":6,"torrent_created_at":"2026-01-23T22:28:03.159398+00:00"}
  ```
  → infoHash `4e60be2d0b87c93ea6fc20d123d74bf9e9379999`, numFiles 6, added = floor(ms/1000) = 1769207283. `{torrent_infohash:"a"*40, torrent_name:"x", torrent_seeders:null}` → seeders 0, leechers 0, sizeBytes 0. Missing / `"tooshort"` hash → dropped. Missing name → name = hash.

---------------------------------------------------------------------------------------------------
## 10. WordPress RSS / FitGirl (`sources/rss.ts`, `sources/fitgirl.ts`)

FitGirl = `fetchWordpressRss("https://fitgirl-repacks.site", "fitgirl", query)`.

```ts
export function unescapeEntities(s: string): string {
  return s
    .replace(/&#0?38;|&amp;/g, "&")
    .replace(/&#8211;|&#8212;/g, "-")
    .replace(/&#8217;|&#0?39;|&apos;/g, "'")
    .replace(/&#8220;|&#8221;|&quot;/g, '"')
    .replace(/&lt;/g, "<")
    .replace(/&gt;/g, ">");
}
const WP_FEED_PAGE_SIZE = 10;
const FEED_DEPTH = 3;
const DEEP_PAGE_RETRIES = 2;
```
- feedUrl(base, query, page): `q=trim(query)`; `url = q ? `${base}/?s=${EURI(q)}&feed=rss2&orderby=relevance` : `${base}/feed/``; page<=1 → url; else `url + (q ? "&" : "?") + "paged=" + page`.
  Tests: `https://x.site/feed/`, `https://x.site/feed/?paged=2`, `https://x.site/?s=elden%20ring&feed=rss2&orderby=relevance&paged=3`.
- fetchFeedPage: non-ok → HttpError(status, `{source} feed returned {status}`); body text. Page 1 retries default (5); deeper pages retries 2.
- Algorithm: fetch page 1 (errors propagate) → parse. `rawCount = count of "<item>"` in page 1 (counts magnet-less news posts too). If rawCount < 10 → return. Else fetch pages 2 and 3 concurrently; each failure → []; append their rows in page order, skipping infoHashes already seen (page-1 rows themselves are NOT deduped among themselves).
- parseRssItems (per `xml.split("<item>").slice(1)`):
  ```
  magnetMatch = item.match(/href="(magnet:\?xt=urn:btih:[^"]+)"/i)  -> else skip
  magnet = unescapeEntities(m1)
  rawHash = magnet.match(/urn:btih:([a-zA-Z0-9]+)/)?.[1] -> else skip
  infoHash = normalizeInfoHash(rawHash)
  name = unescapeEntities(item.match(/<title>(.*?)<\/title>/)?.[1] ?? "Unknown Title")   // no s-flag: single line
  added = parseUnixSeconds(item.match(/<pubDate>(.*?)<\/pubDate>/)?.[1] ?? "") ?? 0     // always present, 0 if unparseable
  { infoHash, name, sizeBytes:0, seeders:0, leechers:0, source, magnet, added }
  ```
- Fixture (rss.test.ts):
  ```xml
  <rss><channel><item><title>Game aaaa…</title><pubDate>Tue, 30 Jun 2026 00:00:00 +0000</pubDate><a href="magnet:?xt=urn:btih:MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43U&amp;dn=x">magnet</a></item></channel></rss>
  ```
  → infoHash `6162636465666768696a6b6c6d6e6f7071727374`, magnet `magnet:?xt=urn:btih:MFRGGZDFMZTWQ2LKNNWG23TPOBYXE43U&dn=x`. `unescapeEntities("a &amp; b &#8211; c&#8217;s") == "a & b - c's"`. `<pubDate>not a date</pubDate>` → added 0. Page-1 404 → error containing "404".

---------------------------------------------------------------------------------------------------
## 11. Custom indexers (`config/indexers.ts` + `sources/feed.ts`)

### 11a. Config parsing (`config.json` key `"indexers"`)
Entry: `{ "name": "mine", "url": "https://host/search?q={query}", "categories": ["movies"] }`.
```
GROUPS = { games:"Games", movies:"Movies", tv:"TV", anime:"Anime" }
slugOf(name) = lower(name).replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "")
```
`parseIndexers(raw)`: undefined → none; not array → problem `"indexers" must be a list`. For each entry i (non-object treated as `{}`):
- `name = typeof name=="string" ? cleanText(name) : ""` (note: cleanText("") → "Untitled"); `slug = slugOf(name)`; `who = slug ? `indexer "${truncate(name,24)}"` : `indexer #${i+1}``; problems are `${who} skipped: ${reason}`.
- Checks in order (reason strings verbatim):
  1. !slug → `it needs a "name" with a letter or digit in it`
  2. slug taken → `its name is already used above`
  3. url not string / not `/^https?:\/\//i` / unparseable → `it needs a "url" starting with http:// or https://`
  4. no `{query}` → `its url has no {query}`
  5. URL has username or password → `its url carries a login (user:pass@), which torlink does not send`
  6. categories: undefined → []; not array → `"categories" must be a list`; each must be string whose `trim().lower()` in GROUPS else `unknown category ${JSON.stringify(c)} (games, movies, tv, anime)`; dedupe groups.
- OK → `feedSource({id: "custom:"+slug, label: name, url, groups})`.
- applyIndexers: read config file (decodeText); unreadable → no problems; JSON parse error → `["the file is not valid JSON, so nothing in it was read"]`. CLI prints each problem to stderr as `torlnk: config.json: {problem}`.

### 11b. Feed search
```ts
export const QUERY_SLOT = "{query}";
export const FEED_TIMEOUT_MS = 45_000;
const MAX_ROWS = 100;
const MAX_FEED_MB = 8;
```
- url = template with every `{query}` replaced by `EURI(trim(query))`. Test: `"https://proxy.example/api?q={query}&cat=2000&key=s3cret"` + `" tom & jerry "` → `https://proxy.example/api?q=tom%20%26%20jerry&cat=2000&key=s3cret`.
- Own 45 s timeout combined with caller signal. retries 1, UA header. Body via readCapped(8 MiB).
- Errors are reworded and **never include the URL**:
  - caller cancelled → rethrow as-is
  - own timeout → HttpError(0, `{label} did not answer in 45s`)
  - non-ok / HttpError with status>0 → HttpError(status, `{label} returned {status}`)
  - other → HttpError(0, `{label} did not answer`)
  - body too large → HttpError(0, `{label} answered with more than 8 MB`)
  - not a feed → HttpError(0, `{label} did not answer with a feed{complaint}`)
  - read>0 && results empty → HttpError(0, `{label} answered with {read} row{s if read!=1}, none with a magnet link, a .torrent file or an info hash`)
- Decode: `decodeText(body, declaredEncoding(body), charset-from-content-type)`; decodeText = UTF-8 strict if valid; else UTF-16LE if BOM FF FE; else first declared label that isn't utf-8 and is known; else lossy UTF-8. Strip leading BOM. `declaredEncoding`: first 200 bytes as latin1, regex `/^\s*<\?xml\b[^>]*?\bencoding\s*=\s*["']([^"']+)["']/i`. Content-type charset regex `/charset\s*=\s*["']?([^"';\s]+)/i`.
- `complaintIn(xml, url)`: attrs of first `/<error\b([^>]*)>/i`; find ATTR with local name `description`; text = decodeEntities(value).trim(); keys = URL query param values (decoded) with len>=4 ++ pathname segments with len>=16; replace each key occurrence with `…`; if text → `: ${truncate(cleanText(text), 80)}` else "".
  Tests: `<error code="100" description="Incorrect user credentials"/>` → `mine did not answer with a feed: Incorrect user credentials`; `description="No access for key s3cret"` → `... No access for key …`; path `/0123456789abcdef0123/api` → `Unknown key …`.
- The FeedReport `{read, skipped}` is attached to the returned list (surfaces in `torlnk search` JSON).
- feedSource: homepage = `URL(url).origin`; reportsHealth false; groups omitted if empty.

### 11c. readFeed(xml, source, base?) — regexes verbatim
```ts
const NAMED = { amp: "&", lt: "<", gt: ">", quot: '"', apos: "'", nbsp: " " };   // nbsp → U+00A0
// decodeEntities: one pass
s.replace(/&(#x[0-9a-f]+|#\d+|[a-z]+);/gi, (whole, body) => named: NAMED[lower(body)] ?? whole;
          numeric (hex if body[1] is x/X): code>0 && code<=0x10ffff ? char(code) : whole)
local(name) = name.slice(name.lastIndexOf(":") + 1).toLowerCase()

const CDATA = /<!\[CDATA\[([\s\S]*?)\]\]>/g;
const TOKEN =
  /<!\[CDATA\[[\s\S]*?\]\]>|<(\/?)([A-Za-z_][\w.:-]*)((?:\s+[\w.:-]+\s*=\s*(?:"[^"]*"|'[^']*'))*)\s*(\/?)>/g;
const ATTR = /([\w.:-]+)\s*=\s*(?:"([^"]*)"|'([^']*)')/g;
const TORRENT_FILE = "torrent file";     // synthetic field name (has a space, can't collide)
const FEED_ROOT = /<(rss|feed|rdf:rdf|channel)[\s>]/i;
const ABSOLUTE = "https?://";
const OR_RELATIVE = "(?:https?://|(?![a-z][a-z0-9+.-]*:))";   // needs lookahead → use fancy-regex or hand-check
typed = new RegExp(`^${lead}\\S+$`, "i");
link  = new RegExp(`^${lead}[^\\s?#]+\\.torrent(?:[?#]\\S*)?$`, "i");
```
- textOf(inner): replace each CDATA section by placeholder `\0{i}\0` holding its literal text, decodeEntities the rest, restore placeholders, trim.
- fieldsOf(item) → Vec<{name, value}>: iterate TOKEN matches; skip CDATA matches (group 2 undefined). For a closing tag (`m1`="/"): if `open.name == name` push `{local(name), textOf(item[open.from..m.index])}`; open=None. For an opening/self-closing tag: attrs = map local(attrName) → decodeEntities(value).trim(); if attrs has `name` AND `value` → push `{lower(attrs.name), attrs.value}`; else push every attr `{attr, v}`. Then if `(attrs.url ?? attrs.href)` exists and `/bittorrent/i` matches `attrs.type ?? ""` push `{TORRENT_FILE, file}`. Then `open = selfClosing ? None : {name, from: end of match}`. (Only leaf elements yield text fields — a nested open resets `open`.)
- pick(fields, nameRe, valueRe=/\S/) = first field where nameRe matches name and valueRe matches value.
- count(fields, nameRe) = pick(..., /^\d{1,9}$/) → number.
- magnetIn(item): `flat = decodeEntities(item.replace(/<!\[CDATA\[|\]\]>/g, " "))`; for each `/magnet:\?[^\s"'<>]+/gi` match: `parseMagnet(decodeEntities(m))` → first success.
- sizeOf(fields, magnet): `raw = pick(/^(size|contentlength)$/)`; bytes = raw ? (`/^\d+$/` ? Number : parseSize) : 0; >0 → bytes; else `Number(magnet.match(/[?&]xl=(\d+)/)?.[1] ?? 0)`.
- torrentFileOf(fields, base?): shape = base ? OR_RELATIVE : ABSOLUTE; `raw = pick(/^torrent file$/, shape.typed) ?? pick(/^(link|url|href)$/, shape.link)`; if raw absent or starts `https?://` (i) → raw; else resolve against base (`new URL(raw, base).href`) or None.
- closed(item): `stray = item.indexOf("<![CDATA[", item.lastIndexOf("]]>") + 1)`; stray==-1 → item else item[..stray].
- toResult(item, source, base):
  ```
  fields = fieldsOf(closed(item)); title = pick(/^title$/)
  id = magnetIn(item)          // whole item, not closed()
  if !id:
    hash = pick(/hash|btih/, /^([a-f0-9]{40}|[a-z2-7]{32})$/i); infoHash = hash ? normalize(hash)
    link = torrentFileOf(fields, base)
    if link:  key = infoHash ?? "link:" + sha1hex(link)[0..16];  id = {infoHash:key, name:"untitled", magnet:"", link}
    elif infoHash: id = {infoHash, name: infoHash, magnet: buildMagnet(infoHash, title ?? infoHash)}
    else return None   // counted as skipped
  seeders = count(/^seed(er)?s?$/); peers = count(/^peers?$/)
  leechers = count(/^leech(er)?s?$/) ?? (peers===undefined ? 0 : max(0, peers - (seeders ?? 0)))
  added = parseUnixSeconds(pick(/^(pubdate|published|updated|date)$/))
  { infoHash: id.infoHash, name: title ?? id.name, sizeBytes: sizeOf(fields, id.magnet), seeders: seeders ?? 0, leechers,
    source, magnet: id.magnet, added? (if defined), healthKnown: true (only if seeders defined), link? (if id.link) }
  ```
- itemsOf(doc): `xml = doc[..=lastIndexOf(">")]`; scan `/<(item|entry)(?:\s[^>]*)?>/gi`; for tag (lowercased) not in `unclosed`: find `</tag\s*>` (case-insens.) from open end; none → add to unclosed, continue; else yield inner slice and resume scanning after the close. (Linear; no catastrophic backtracking.)
- readFeed: dedupe by infoHash (first wins), read += 1 per item, skipped += 1 per None; results = **stable** sort by seeders desc, take 100; `isFeed = read > 0 || FEED_ROOT.test(xml)`.
- Fixture (feed.test.ts, `pairsMagnet`, wrap in `<?xml version="1.0" encoding="UTF-8"?><rss version="2.0"><channel><title>Index</title>…</channel></rss>`):
  ```xml
  <item>
    <title>Alpha Release 1080p</title>
    <pubDate>Sat, 11 Apr 2026 21:34:00 -0600</pubDate>
    <size>388895872</size>
    <link>magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&amp;dn=Alpha+Release&amp;tr=udp:%2F%2Ft.example:1337</link>
    <enclosure url="magnet:?xt=urn:btih:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa&amp;dn=Alpha+Release&amp;tr=udp:%2F%2Ft.example:1337" length="388895872" type="application/x-bittorrent" />
    <x:attr name="seeders" value="120" />
    <x:attr name="peers" value="150" />
    <x:attr name="infohash" value="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" />
    <x:attr name="minimumratio" value="1" />
    <x:attr name="minimumseedtime" value="172800" />
  </item>
  ```
  → exactly `{infoHash:"a"*40, name:"Alpha Release 1080p", sizeBytes:388895872, seeders:120, leechers:30, source:"custom:mine", magnet:"magnet:?xt=urn:btih:aaaa…&dn=Alpha+Release&tr=udp:%2F%2Ft.example:1337", added: 1775964840, healthKnown:true}`.
  More: `<n:seeders>38</n:seeders><n:leechers>4</n:leechers><n:infoHash>c…</n:infoHash><n:size>1.5 GiB</n:size>` + `<link>https://index.example/download/1.torrent</link>` → infoHash c…, sizeBytes round(1.5*1024^3), magnet "" and link set (hash + .torrent link → added via file). Link-only enclosure `https://proxy.example/dl/site/?apikey=s3cret&amp;path=abc` typed `application/x-bittorrent` → infoHash `/^link:[a-f0-9]{16}$/`. `<link>https://index.example/view/9?name=zeta.torrent</link>` + jpeg enclosure → skipped. `<html><body>Sign in</body></html>` → isFeed false; empty `<rss>` → isFeed true, read 0.

---------------------------------------------------------------------------------------------------
## 12. `.torrent` file & link (`sources/torrentFile.ts`)

- `MAX_TORRENT_BYTES = 16 * 1024 * 1024`; `LINK_TIMEOUT_MS = 45_000`; `MAX_HOPS = 5`.
- readParsed(bytes): reject if `bytes[0] != b'd'` or `len == 20`. Bencode-decode (parse-torrent semantics): infoHash = lowercase hex SHA1 of raw `info` dict bytes; name = `info["name.utf-8"] || info.name || infoHash`; announce = flatten `announce-list` if non-empty else [`announce`], deduped, strings only; private = `info.private == 1`. Invalid torrent (missing info/name/pieces/piece length/length|files) → None.
  Result `{infoHash, name, magnet: buildMagnet(infoHash, name, announce, private ? [] : TRACKERS), torrentFile: bytes, private?: true}`.
- magnetFromTorrentBytes: empty or > cap → None; errors → None. magnetFromTorrentFile(path): must be regular file, 0 < size <= cap.
- readTorrentLink(link, timeout=45s): one overall deadline. Loop hop 0..=5: URL must parse (else "silent" error); URL with username/password → Error(`the torrent link carries a login, which torlink does not send`); GET with UA, **redirect manual**, no retry. 3xx with Location: if Location parses as magnet → return it; else resolve relative to current; must be http(s) else break; continue. Non-ok → Error(`the torrent link returned {status}`). Else readCapped(16 MiB) → magnetFromTorrentBytes → return or break. After loop → Error(`the torrent link did not lead to a torrent`). Silent error: deadline hit → `the torrent link did not answer in 45s` else `the torrent link did not answer`. Messages never contain the URL.

---------------------------------------------------------------------------------------------------
## 13. Cache (`sources/cache.ts`)

```
TTL_MS = 5 * 60 * 1000; MAX_ENTRIES = 100
key = `${sourceId}::${query.trim().toLowerCase()}`
cachedSearch(source, query): hit within TTL → return cached; else results = source.search(query);
  remove key, insert {at: now, results} (moves to newest); while size > 100 evict oldest-inserted. Errors are not cached.
```
Process-global (Rust: `Mutex<IndexMap>` or `LinkedHashMap`). In a one-shot CLI it only matters within one process. The feed report must survive a cache hit (store it with the entry).

---------------------------------------------------------------------------------------------------
## 14. Dedupe (`ui/dedupe.ts`) — by infoHash

```
dedupeResults(list): ordered map infoHash -> row (position = first occurrence); for each r: existing ? merge(existing, r) : r
merge(a, b):   // a = existing
  [win, lost] = b.seeders > a.seeders ? [b, a] : [a, b]      // tie → existing wins
  link = win.link ?? lost.link
  { ...win,
    magnet: win.magnet ? mergeMagnetTrackers(win.magnet, [lost.magnet]) : lost.magnet,
    numFiles: win.numFiles ?? lost.numFiles,
    added: win.added ?? lost.added,
    link (if any) }
```
Every other field (name, source, size, leechers, healthKnown) is the winner's.

## 15. Sort (`ui/sort.ts`)

Default order (used by both TUI "none" and `torlnk search`), stable, in place:
```
sort by seeders desc, then (added ?? 0) desc
```
TUI cycle (`s` key): none → size asc → size desc → seeders asc → seeders desc → source asc → source desc → added asc → added desc → none. Comparators (mul = asc?1:-1; all stable, on a copy):
- size: `mul*(a.size-b.size) || b.seeders-a.seeders`
- seeders: `mul*(a.seeders-b.seeders) || (b.added??0)-(a.added??0)`
- source: `mul*a.source.localeCompare(b.source) || b.seeders-a.seeders`
- added: `mul*((a.added??0)-(b.added??0)) || b.seeders-a.seeders`
Labels: none → `default`; else `"{field} ▴"` (asc) / `"{field} ▾"` (desc).

## 16. Filter (`ui/filter.ts`)

`filterResults(list, hideDead, textFilter="")`:
1. hideDead: keep `r.seeders > 0 || !(r.healthKnown ?? getSource(r.source).reportsHealth)`.
2. text = lower(trim(textFilter)); if non-empty: `tokens = text.split(/\s+/)`; per row with `name = lower(r.name)`:
   - not every token a substring → score 0 (dropped)
   - score = 10; if `name.includes(tokens.join(" "))` +50; else if tokens appear in order (`idx = name.indexOf(token, lastIndex+1)`, fail if -1 or idx < lastIndex) +20.
   - keep score>0, **stable** sort by score desc.
No field syntax (no `size:` / `seeders:` operators) — plain whitespace tokens, AND semantics.

---------------------------------------------------------------------------------------------------
## 17. `torlnk search` (`cli/search.ts`, `cli/args.ts`, `index.tsx`)

CLI: `torlnk search <query words…> [--category games|movies|tv|anime] [--timeout <dur>]`
- Only flags `category` and `timeout` allowed; errors: `search (unknown --X)`, `search (invalid --X)` (dangling `--…` in rest), `search (missing query)`, `search (invalid timeout 'X')` (null or 0), `search (invalid category 'X')`. query = rest.join(" ").trim().
- parseDuration: `/^(\d+)(s|m|h|d)?$/` on trim/lower; unit default `s`; mult s=1000, m=60000, h=3600000, d=86400000.
- `DEFAULT_SEARCH_TIMEOUT_MS = 45_000`, `SETTLE_GRACE_MS = 1_000`, `MAX_TIMER_MS = 2**31 - 1` (timeout clamped to it).

runSearch:
1. sources = all (category "all") or the category's group list.
2. All sources run concurrently through `cachedSearch(source, query, {signal})`. At timeout → abort signal; after +1 s grace, any still-pending source is cut off.
3. Per source outcome:
   - cut off, or deadline aborted and results empty, or threw after deadline → `{ok:false, count:0, error:"timed out after {timeoutMs/1000}s", code:"timeout"}` (JS number formatting: `45`, `1.5`)
   - success → `{ok:true, count:n, error:null, code:null}` plus for feed sources `read, skipped`
   - error → `{ok:false, count:0, error: message, code: HttpError&&status>0 ? "HTTP {status}" : "no response"}`
4. results = defaultOrder(dedupeResults(all rows in source order)), then rows whose infoHash starts with `link:` get `infoHash: ""` (after dedupe).
5. exitCode = 0 if any outcome ok, else 1.
6. Print one line `JSON.stringify(document) + "\n"` to stdout; indexer config problems go to stderr.

Document shape (compact JSON, key order as shown; `sources` keys in source-selection order):
```json
{
  "query": "dune",
  "category": "movies",
  "count": 2,
  "sources": {
    "yts": {"ok": true, "count": 1, "error": null, "code": null},
    "tpb-movies": {"ok": true, "count": 2, "error": null, "code": null},
    "bittorrented": {"ok": false, "count": 0, "error": "source unavailable", "code": "HTTP 503"},
    "custom:mine": {"ok": true, "count": 2, "error": null, "code": null, "read": 3, "skipped": 1}
  },
  "results": [
    {"infoHash": "…", "name": "…", "sizeBytes": 0, "seeders": 20, "leechers": 0, "numFiles": 2,
     "source": "tpb-movies", "magnet": "magnet:?…", "added": 1700000000}
  ]
}
```
`category` is `"all"` when none given. TorrentResult keys appear in the order each source builds them (see per-source object literals); optional keys absent when None; `link` IS printed. Suggested Rust: `#[serde(rename_all="camelCase")]` with `skip_serializing_if = "Option::is_none"`, field order: infoHash, name, sizeBytes, seeders, leechers, numFiles, source, magnet, added, healthKnown, link (minor key-order drift vs TS is harmless for JSON consumers).

---------------------------------------------------------------------------------------------------
## 18. User trackers (`config/trackers.ts`) — not the defaults (defaults are §2)

```ts
const VALID_SCHEME = /^(udp|https?|wss?):\/\//i;
parseTrackers(input): split /[\s,]+/, trim, keep VALID_SCHEME, dedupe, preserve order
formatTrackers(t) = t.join(", ")
```
trackersStatus(saved, fieldText) strings (TUI): unchanged → `none saved · comma or space separated` | `{n} saved · comma or space separated · empty clears`; no tokens → `{savedLabel} → empty clears all`; else `{savedLabel} → will save {n}` + (` · {k} ignored` if k>0). savedLabel = `none saved` | `{n} saved`.

---------------------------------------------------------------------------------------------------
## 19. Gotchas checklist for the Rust author
1. USP vs EURI encoding per source (yts/eztv/nyaa/subsplease/bittorrented = USP with `+`; tpb/wordpress/custom feed = EURI `%20`; magnet dn/tr = EURI).
2. parseUnixSeconds keeps fractional seconds; bittorrented floors; wordpress rss defaults added to 0; others omit.
3. All seeder/score sorts must be **stable** (`slice::sort_by` is stable — good).
4. nyaa/subsplease/rss-page-1 use 5 retries; others 1 or less.
5. EZTV recent-index is a 5-min process-global cache separate from §13.
6. Feed errors must never contain the URL (keys). readTorrentLink same.
7. `OR_RELATIVE` uses a negative lookahead — the `regex` crate lacks lookaround; implement by hand (`starts_with http(s)://` OR not matching `^[a-z][a-z0-9+.-]*:` case-insensitively).
8. Nyaa tag regex uses `.*?` with `s` flag (regex crate: `(?s)`), and tag names contain `:` (escape not required).
9. Tie in dedupe → the earlier row wins; dedupe map preserves first-seen position.
