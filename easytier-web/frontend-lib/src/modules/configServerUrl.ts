/** Path prefix for config-server WebSocket on the API listener (`api-ws`). */
export const CONFIG_SERVER_WS_PATH_PREFIX = '__et_ws'

/** Default plain-`ws` port when API and config share the console port. */
export const CONFIG_SERVER_DEFAULT_PORT = 22020

/** Schemes offered in the GUI. Legacy `udp`/`tcp` remain parseable only. */
export type ConfigServerScheme = 'wss' | 'ws' | 'udp' | 'tcp'

/** Protocols shown in the config-server form (WebSocket only). */
export const CONFIG_SERVER_SCHEMES: ConfigServerScheme[] = ['wss', 'ws']

const CONFIG_SERVER_PARSE_SCHEMES: ConfigServerScheme[] = ['wss', 'ws', 'udp', 'tcp']

export const CONFIG_SERVER_DEFAULT_SCHEME: ConfigServerScheme = 'wss'

export type ConfigServerUrlParts = {
  scheme: ConfigServerScheme
  host: string
  /** Empty string means “use scheme default / omit from URL”. */
  port: string
  token: string
}

export function defaultPortForScheme(scheme: ConfigServerScheme): number | undefined {
  switch (scheme) {
    case 'wss':
      return undefined
    case 'ws':
    case 'udp':
    case 'tcp':
      return CONFIG_SERVER_DEFAULT_PORT
  }
}

function formatAuthority(host: string, port: number | undefined): string {
  const trimmed = host.trim()
  let normalized = trimmed
  if (trimmed.includes(':') && !trimmed.startsWith('['))
    normalized = `[${trimmed}]`
  if (port == null || Number.isNaN(port))
    return normalized
  return `${normalized}:${port}`
}

function pathForScheme(scheme: ConfigServerScheme, token: string): string {
  const t = token.trim()
  if (scheme === 'ws' || scheme === 'wss')
    return `/${CONFIG_SERVER_WS_PATH_PREFIX}/${t}`
  return `/${t}`
}

/** Build a full config-server URL from form fields. */
export function buildConfigServerUrl(parts: ConfigServerUrlParts): string | undefined {
  const scheme = parts.scheme
  const host = parts.host.trim()
  const token = parts.token.trim()
  if (!host || !token)
    return undefined

  let port: number | undefined
  const rawPort = parts.port.trim()
  if (rawPort) {
    const n = Number.parseInt(rawPort, 10)
    if (Number.isNaN(n) || n < 1 || n > 65535)
      return undefined
    port = n
  }
  else {
    port = defaultPortForScheme(scheme)
  }

  if (scheme === 'wss' && port === 443)
    port = undefined

  const authority = formatAuthority(host, port)
  return `${scheme}://${authority}${pathForScheme(scheme, token)}`
}

function isConfigServerScheme(value: string): value is ConfigServerScheme {
  return (CONFIG_SERVER_PARSE_SCHEMES as string[]).includes(value)
}

/**
 * Parse a config-server URL into form fields.
 * Returns null when the input is empty or not a usable URL.
 */
export function parseConfigServerUrl(input: string): ConfigServerUrlParts | null {
  const trimmed = input.trim()
  if (!trimmed)
    return null

  let url: URL
  try {
    url = new URL(trimmed)
  }
  catch {
    return null
  }

  const schemeRaw = url.protocol.replace(/:$/, '')
  if (!isConfigServerScheme(schemeRaw))
    return null

  const scheme = schemeRaw
  const host = url.hostname
  if (!host)
    return null

  const segments = url.pathname.split('/').filter(Boolean)
  if (!segments.length)
    return null

  const token = decodeURIComponent(segments[segments.length - 1])
  if (!token)
    return null

  const port = url.port || ''

  return { scheme, host, port, token }
}

/** Ensure ws/wss single-segment paths gain `/__et_ws/<token>` (CLI/GUI paste). */
export function normalizeConfigServerUrl(input: string): string | undefined {
  const trimmed = input.trim()
  if (!trimmed)
    return undefined
  let url: URL
  try {
    url = new URL(trimmed)
  }
  catch {
    return undefined
  }
  const scheme = url.protocol.replace(/:$/, '')
  if (scheme !== 'ws' && scheme !== 'wss')
    return trimmed

  const segments = url.pathname.split('/').filter(Boolean)
  if (segments.length === 0)
    return trimmed
  if (segments[0] === CONFIG_SERVER_WS_PATH_PREFIX)
    return trimmed
  if (segments.length !== 1)
    return trimmed

  url.pathname = `/${CONFIG_SERVER_WS_PATH_PREFIX}/${segments[0]}`
  return url.href
}
