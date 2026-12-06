resource "cloudflare_ruleset" "redirects" {
  for_each = var.redirect_zones

  zone_id     = each.value.zone_id
  name        = "ohmsm canonical redirects"
  description = "308 permanent redirects to ${var.canonical_origin}"
  kind        = "zone"
  phase       = "http_request_dynamic_redirect"

  rules = concat(
    [
      for host in each.value.hostnames : {
        action      = "redirect"
        description = "Redirect ${host} to ${var.canonical_origin}"
        enabled     = true
        expression  = "(http.host eq \"${host}\")"
        action_parameters = {
          from_value = {
            status_code           = 308
            preserve_query_string = true
            target_url = {
              expression = "concat(\"${var.canonical_origin}\", http.request.uri.path)"
            }
          }
        }
      }
    ],
    [
      for pp in each.value.path_prefixes : {
        action      = "redirect"
        description = "Redirect ${pp.hostname}${pp.prefix} to ${var.canonical_origin}"
        enabled     = true
        expression  = "(http.host eq \"${pp.hostname}\" and (http.request.uri.path eq \"${pp.prefix}\" or starts_with(http.request.uri.path, \"${pp.prefix}/\")))"
        action_parameters = {
          from_value = {
            status_code           = 308
            preserve_query_string = true
            target_url = {
              expression = "concat(\"${var.canonical_origin}\", regex_replace(http.request.uri.path, \"^${pp.prefix}/?\", \"/\"))"
            }
          }
        }
      }
    ]
  )
}
