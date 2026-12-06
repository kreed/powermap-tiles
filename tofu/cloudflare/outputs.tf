output "tunnel_id" {
  value       = cloudflare_zero_trust_tunnel_cloudflared.tiles.id
  description = "Cloudflare Tunnel UUID."
}

output "tunnel_token" {
  value = base64encode(jsonencode({
    a = var.account_id
    t = cloudflare_zero_trust_tunnel_cloudflared.tiles.id
    s = random_bytes.tunnel_secret.base64
  }))
  sensitive   = true
  description = "Cloudflare Tunnel token for cloudflared (store in a Kubernetes Secret referenced by cloudflared.existingSecret)."
}

output "origin_url" {
  value       = "https://${var.origin_hostname}"
  description = "Proxied tunnel origin URL to set as TILE_ORIGIN_URL in powermap-web's wrangler.jsonc."
}

output "r2_bucket_name" {
  value       = var.enable_r2_history ? cloudflare_r2_bucket.history[0].name : null
  description = "Name of the R2 bucket for power-history.pmtiles (when enabled)."
}
