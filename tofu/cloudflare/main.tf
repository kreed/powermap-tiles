resource "random_bytes" "tunnel_secret" {
  length = 32
}

resource "cloudflare_zero_trust_tunnel_cloudflared" "tiles" {
  account_id    = var.account_id
  name          = var.tunnel_name
  config_src    = "cloudflare"
  tunnel_secret = random_bytes.tunnel_secret.base64
}

resource "cloudflare_zero_trust_tunnel_cloudflared_config" "tiles" {
  account_id = var.account_id
  tunnel_id  = cloudflare_zero_trust_tunnel_cloudflared.tiles.id

  config = {
    ingress = [
      {
        hostname = var.origin_hostname
        path     = "^/power(/.*)?$"
        service  = var.martin_service_url
      },
      {
        hostname = var.origin_hostname
        path     = "^/health$"
        service  = var.martin_service_url
      },
      {
        service = "http_status:404"
      }
    ]
  }
}

resource "cloudflare_dns_record" "origin" {
  zone_id = var.zone_id
  name    = var.origin_hostname
  type    = "CNAME"
  content = "${cloudflare_zero_trust_tunnel_cloudflared.tiles.id}.cfargotunnel.com"
  proxied = true
  ttl     = 1
}

resource "cloudflare_r2_bucket" "history" {
  count      = var.enable_r2_history ? 1 : 0
  account_id = var.account_id
  name       = var.r2_bucket_name
  location   = "WNAM"
}
