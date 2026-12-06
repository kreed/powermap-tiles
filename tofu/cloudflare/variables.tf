variable "account_id" {
  type        = string
  description = "Cloudflare account ID."
}

variable "zone_id" {
  type        = string
  description = "Cloudflare zone ID for the root domain (e.g. kreed.org)."
}

variable "origin_hostname" {
  type        = string
  description = "Single-level subdomain under the zone used as the proxied Cloudflare Tunnel origin for the Worker (e.g. power-origin.kreed.org)."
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
