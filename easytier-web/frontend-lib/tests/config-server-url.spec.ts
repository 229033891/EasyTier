import { describe, expect, it } from 'vitest'
import {
  buildConfigServerUrl,
  normalizeConfigServerUrl,
  parseConfigServerUrl,
} from '../src/modules/configServerUrl'

describe('configServerUrl', () => {
  it('builds wss with /__et_ws and omits default https port', () => {
    expect(
      buildConfigServerUrl({
        scheme: 'wss',
        host: 'et.example.com',
        port: '',
        token: 'admin',
      }),
    ).toBe('wss://et.example.com/__et_ws/admin')
  })

  it('builds ws with default port 22020 and /__et_ws', () => {
    expect(
      buildConfigServerUrl({
        scheme: 'ws',
        host: '127.0.0.1',
        port: '',
        token: 'admin',
      }),
    ).toBe('ws://127.0.0.1:22020/__et_ws/admin')
  })

  it('parses and round-trips a wss url', () => {
    const parts = parseConfigServerUrl('wss://et.example.com/__et_ws/admin')
    expect(parts).toEqual({
      scheme: 'wss',
      host: 'et.example.com',
      port: '',
      token: 'admin',
    })
    expect(buildConfigServerUrl(parts!)).toBe('wss://et.example.com/__et_ws/admin')
  })

  it('normalizes bare wss token path', () => {
    expect(normalizeConfigServerUrl('wss://et.example.com/admin')).toBe(
      'wss://et.example.com/__et_ws/admin',
    )
  })

  it('no longer parses removed tcp config-server urls', () => {
    expect(parseConfigServerUrl('tcp://127.0.0.1:22020/admin')).toBeNull()
  })
})
