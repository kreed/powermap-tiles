import http from "k6/http";
import { check } from "k6";
import { Trend } from "k6/metrics";

const BASE_URL = (__ENV.BASE_URL || "http://localhost:3000").replace(/\/$/, "");
const SOURCE = __ENV.SOURCE || "power";
const CORPUS_FILE = __ENV.CORPUS || "./tiles.json";
const corpus = JSON.parse(open(CORPUS_FILE));

const BUCKETS = Object.keys(corpus);
const ALL_TILES = BUCKETS.flatMap((bucket) =>
  corpus[bucket].map((tile) => ({ ...tile, bucket })),
);

const latencyByBucket = {
  z0_z5: new Trend("tile_latency_z0_z5", true),
  z6_z9: new Trend("tile_latency_z6_z9", true),
  z10_z12: new Trend("tile_latency_z10_z12", true),
  z13_z14: new Trend("tile_latency_z13_z14", true),
  ocean: new Trend("tile_latency_ocean", true),
};

const bytesByBucket = {
  z0_z5: new Trend("tile_bytes_z0_z5"),
  z6_z9: new Trend("tile_bytes_z6_z9"),
  z10_z12: new Trend("tile_bytes_z10_z12"),
  z13_z14: new Trend("tile_bytes_z13_z14"),
  ocean: new Trend("tile_bytes_ocean"),
};

export const options = {
  vus: Number(__ENV.VUS || 4),
  duration: __ENV.DURATION || "20s",
  thresholds: {
    checks: ["rate==1"],
    http_req_failed: ["rate==0"],
    tile_latency_z0_z5: ["p(95)<250"],
    tile_latency_z6_z9: ["p(95)<250"],
    tile_latency_z10_z12: ["p(95)<150"],
    tile_latency_z13_z14: ["p(95)<150"],
    tile_bytes_z0_z5: ["max<409600"],
    tile_bytes_z6_z9: ["max<409600"],
    tile_bytes_z10_z12: ["max<409600"],
    tile_bytes_z13_z14: ["max<409600"],
  },
};

export default function () {
  const tile = ALL_TILES[Math.floor(Math.random() * ALL_TILES.length)];
  const url = `${BASE_URL}/${SOURCE}/${tile.z}/${tile.x}/${tile.y}`;
  const res = http.get(url, {
    headers: { "Accept-Encoding": "gzip" },
    responseType: "binary",
    tags: { bucket: tile.bucket, z: String(tile.z) },
  });

  check(res, {
    "status is 200 or 204": (r) => r.status === 200 || r.status === 204,
  });

  if (latencyByBucket[tile.bucket]) {
    latencyByBucket[tile.bucket].add(res.timings.duration);
    // k6 transparently decompresses gzip into res.body; prefer Content-Length for actual wire bytes.
    const cl = Number(res.headers["Content-Length"]);
    const wireBytes = Number.isFinite(cl) && cl > 0 ? cl : (res.body ? res.body.byteLength : 0);
    bytesByBucket[tile.bucket].add(wireBytes);
  }
}
