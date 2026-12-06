variable "account_id" {
  type        = string
  description = "Cloudflare account ID."
}

variable "zone_id" {
  type        = string
  description = "Cloudflare zone ID for the canonical domain (e.g. ohmsm.org)."
}

variable "origin_hostname" {
  type        = string
  description = "Subdomain under the zone used as the proxied Cloudflare Tunnel origin for the Worker (e.g. origin.ohmsm.org)."
}

variable "canonical_origin" {
  type        = string
  default     = "https://ohmsm.org"
  description = "Canonical public origin (target for optional redirect rules)."
}

variable "redirect_zones" {
  type = map(object({
    zone_id   = string
    hostnames = optional(list(string), [])
    path_prefixes = optional(list(object({
      hostname = string
      prefix   = string
    })), [])
  }))
  default     = {}
  description = "Optional map of Cloudflare zones to configure 308 permanent redirects to canonical_origin (preserving path and query string; browsers preserve URL hash)."
}

variable "tunnel_name" {
  type        = string
  default     = "powermap-tiles"
  description = "Name of the Cloudflare Tunnel."
}

variable "martin_service_url" {
  type        = string
  default     = "http://powermap-martin:3000"
  description = "In-cluster HTTP URL of the Martin tile service."
}

variable "enable_r2_history" {
  type        = bool
  default     = true
  description = "Whether to provision an R2 bucket for P1b temporal power-history.pmtiles."
}

variable "r2_bucket_name" {
  type        = string
  default     = "powermap-history"
  description = "Name of the Cloudflare R2 bucket for historical PMTiles."
}
