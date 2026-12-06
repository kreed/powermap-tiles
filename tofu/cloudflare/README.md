# Cloudflare OpenTofu Module (`powermap-tiles`)

Provisions the Cloudflare edge resources needed to front a self-hosted `powermap-tiles` Kubernetes deployment:

- Outbound-only **Cloudflare Tunnel** restricted strictly to `/power/*` and `/health` (never exposing `/metrics`).
- Proxied `CNAME` record for `origin_hostname` (consumed as `TILE_ORIGIN_URL` by `powermap-web`'s Cloudflare Worker).
- Optional **R2 bucket** for P1b `power-history.pmtiles`.

## Example Usage

```hcl
module "powermap_cloudflare" {
  source = "git::https://github.com/<owner>/powermap-tiles.git//tofu/cloudflare?ref=v2.0.0"

  account_id         = var.cloudflare_account_id
  zone_id            = var.cloudflare_zone_id
  origin_hostname    = "power-origin.kreed.org"
  martin_service_url = "http://powermap-martin.power.svc.cluster.local:3000"
  enable_r2_history  = true
  r2_bucket_name     = "powermap-history"
}
```
