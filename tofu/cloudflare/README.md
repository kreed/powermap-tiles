# Cloudflare OpenTofu Module (`powermap-tiles`)

Provisions the Cloudflare edge resources needed to front a `powermap-tiles` Kubernetes deployment:

- Outbound-only **Cloudflare Tunnel** restricted strictly to `/power/*` and `/health` (never exposing `/metrics`).
- Proxied `CNAME` record for `origin_hostname` (consumed as `TILE_ORIGIN_URL` by `powermap-web`'s Cloudflare Worker).
- Optional **R2 bucket** for P1b `power-history.pmtiles`.
- Optional **308 Redirect Rulesets** (`redirect_zones`) to permanently redirect legacy/alternate domains and paths to `canonical_origin` while preserving paths, query strings, and browser URL hashes.

## Example Usage

```hcl
module "ohmsm_cloudflare" {
  source = "git::https://github.com/kreed/powermap-tiles.git//tofu/cloudflare?ref=v2"

  account_id         = var.cloudflare_account_id
  zone_id            = var.ohmsm_org_zone_id
  origin_hostname    = "origin.ohmsm.org"
  canonical_origin   = "https://ohmsm.org"
  martin_service_url = "http://powermap-martin.power.svc.cluster.local:3000"
  enable_r2_history  = true
  r2_bucket_name     = "powermap-history"

  redirect_zones = {
    ohmsm_com = {
      zone_id   = var.ohmsm_com_zone_id
      hostnames = ["ohmsm.com", "www.ohmsm.com"]
    }
    kreed_org = {
      zone_id   = var.kreed_org_zone_id
      hostnames = ["power.kreed.org"]
      path_prefixes = [
        { hostname = "kreed.org", prefix = "/power" }
      ]
    }
  }
}
```
