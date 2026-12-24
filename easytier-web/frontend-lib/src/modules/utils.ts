import { IPv4, IPv6 } from 'ip-num/IPNumber'
import { Ipv4Addr, Ipv4Inet, Ipv6Addr } from '../types/network'

export function ipv4ToString(ip: Ipv4Addr | null | undefined) {
    if (!ip) {
        return ''
    }
    return IPv4.fromNumber(ip.addr ?? 0).toString()
}

export function ipv4InetToString(ip: Ipv4Inet | undefined) {
    if (ip?.address === undefined) {
        return 'undefined'
    }
    return `${ipv4ToString(ip.address)}/${ip.network_length ?? 0}`
}

export function ipv6ToString(ip: Ipv6Addr | null | undefined) {
    if (!ip) {
        return ''
    }
    return IPv6.fromBigInt(
        (BigInt(ip.part1 ?? 0) << BigInt(96))
        + (BigInt(ip.part2 ?? 0) << BigInt(64))
        + (BigInt(ip.part3 ?? 0) << BigInt(32))
        + BigInt(ip.part4 ?? 0),
    ).toString()
}

function toHexString(uint64: bigint, padding = 9): string {
    let hexString = uint64.toString(16);
    while (hexString.length < padding) {
        hexString = '0' + hexString;
    }
    return hexString;
}

function uint32ToUuid(part1: number, part2: number, part3: number, part4: number): string {
    // 将两个 uint64 转换为 16 进制字符串
    const part1Hex = toHexString(BigInt(part1), 8);
    const part2Hex = toHexString(BigInt(part2), 8);
    const part3Hex = toHexString(BigInt(part3), 8);
    const part4Hex = toHexString(BigInt(part4), 8);

    // 构造 UUID 格式字符串
    const uuid = `${part1Hex.substring(0, 8)}-${part2Hex.substring(0, 4)}-${part2Hex.substring(4, 8)}-${part3Hex.substring(0, 4)}-${part3Hex.substring(4, 8)}${part4Hex.substring(0, 12)}`;

    return uuid;
}

export interface UUID {
    part1?: number;
    part2?: number;
    part3?: number;
    part4?: number;
}

export function UuidToStr(uuid: UUID | null | undefined): string {
    if (!uuid) {
        return '';
    }
    return uint32ToUuid(uuid.part1 ?? 0, uuid.part2 ?? 0, uuid.part3 ?? 0, uuid.part4 ?? 0);
}

/** Format machine client_url for list display (host:port); full URL stays in tooltip. */
export function formatClientUrl(clientUrl: string | null | undefined): string {
    if (!clientUrl) {
        return '';
    }
    try {
        const u = new URL(clientUrl);
        if (u.hostname && u.port) {
            return `${u.hostname}:${u.port}`;
        }
        if (u.hostname) {
            return u.hostname;
        }
    } catch {
        // fall through
    }
    return clientUrl;
}

/**
 * Parse epoch seconds/ms or RFC3339 (with offset/Z) into unix milliseconds.
 * Returns null when the value cannot be parsed.
 */
export function parseEventTimeMs(time: unknown): number | null {
  if (time == null || time === '')
    return null
  if (typeof time === 'number') {
    if (!Number.isFinite(time))
      return null
    // Heuristic: values below 1e12 are unix seconds (year ~2001 in ms).
    return time < 1e12 ? time * 1000 : time
  }
  const raw = String(time).trim()
  if (!raw)
    return null
  if (/^-?\d+(\.\d+)?$/.test(raw)) {
    const n = Number(raw)
    if (!Number.isFinite(n))
      return null
    return n < 1e12 ? n * 1000 : n
  }
  const parsed = Date.parse(raw)
  return Number.isFinite(parsed) ? parsed : null
}

/**
 * Format a timestamp for UI display as absolute local date+time
 * (e.g. `2026/10/06 16:14:05`). Accepts epoch s/ms or RFC3339.
 * Returns the raw value when it cannot be parsed, never throws.
 */
export function formatEventTime(time: unknown): string {
  const timestamp = parseEventTimeMs(time)
  if (timestamp == null) {
    return String(time ?? '')
  }
  return new Date(timestamp).toLocaleString(undefined, {
    year: 'numeric',
    month: '2-digit',
    day: '2-digit',
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hour12: false,
  })
}

/** Log lines start with `YYYY-MM-DDTHH:MM:SS(.mmm)Z` — keep files UTC, localize for UI. */
const LOG_UTC_TIMESTAMP = /^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d{1,9})?)Z/gm

/**
 * Rewrite leading UTC (`…Z`) timestamps in log file text to local display form.
 * Does not mutate the on-disk log format — display only.
 */
export function localizeLogTimestamps(content: string): string {
  if (!content)
    return content
  return content.replace(LOG_UTC_TIMESTAMP, (match) => {
    const local = formatEventTime(match)
    return local || match
  })
}

export type ApiErrorKind =
    | 'timeout'
    | 'client_not_found'
    | 'not_found'
    | 'revision_conflict'
    | 'ownership_conflict'
    | 'delete_managed_by_console'
    | 'edit_locked_by_console'
    | 'validation'
    | 'unauthorized'
    | 'db_error'
    | 'internal_error'
    | 'rpc_execution'
    | 'rpc_tunnel'
    | 'rpc_shutdown'
    | 'rpc_error'
    | 'unknown'

export interface ApiErrorPayload {
    message: string
    code?: string
    /** Present on managed-config revision conflicts (CAS). */
    current_config_revision?: string
}

function asRecord(value: unknown): Record<string, unknown> | undefined {
    if (value && typeof value === 'object') {
        return value as Record<string, unknown>
    }
    return undefined
}

function readStringField(record: Record<string, unknown> | undefined, key: string): string | undefined {
    const value = record?.[key]
    return typeof value === 'string' && value.trim() ? value : undefined
}

/** Unwrap axios / Tauri / plain API error bodies into `{ message, code? }`. */
export function extractApiErrorPayload(error: unknown): ApiErrorPayload {
    const axiosData = asRecord(asRecord(error)?.response)?.data
    const candidates: unknown[] = [
        axiosData,
        asRecord(error)?.data,
        error,
    ]
    // A payload may carry a stable `code` with no human copy (the console does
    // exactly that for `edit_locked`). Remember it so classification still works
    // when the final fallback produces a placeholder message.
    let codeWithoutMessage: string | undefined
    // Axios attaches its own transport codes (`ERR_BAD_REQUEST`, …) to the
    // error object; those must not mask a server-provided code remembered
    // from an earlier body-only candidate.
    const pickCode = (own: string | undefined): string | undefined =>
        own && !own.startsWith('ERR_') ? own : codeWithoutMessage

    for (const candidate of candidates) {
        if (typeof candidate === 'string') {
            const trimmed = candidate.trim()
            if (!trimmed) {
                continue
            }
            if (trimmed.startsWith('{') || trimmed.startsWith('[')) {
                try {
                    const parsed = JSON.parse(trimmed) as unknown
                    const record = asRecord(parsed)
                    const message = readStringField(record, 'message')
                    if (message) {
                        return {
                            message,
                            code: pickCode(readStringField(record, 'code')),
                            current_config_revision: readStringField(
                                record,
                                'current_config_revision',
                            ),
                        }
                    }
                    codeWithoutMessage ??= readStringField(record, 'code')
                } catch {
                    // keep raw string
                }
            }
            return { message: trimmed, code: codeWithoutMessage }
        }

        const record = asRecord(candidate)
        const message = readStringField(record, 'message')
        if (message) {
            return {
                message,
                code: pickCode(readStringField(record, 'code')),
                current_config_revision: readStringField(
                    record,
                    'current_config_revision',
                ),
            }
        }
        codeWithoutMessage ??= readStringField(record, 'code')
    }

    if (error instanceof Error && error.message.trim()) {
        return { message: error.message, code: codeWithoutMessage }
    }

    return { message: String(error ?? ''), code: codeWithoutMessage }
}

export function classifyApiError(payload: ApiErrorPayload): ApiErrorKind {
    const code = (payload.code ?? '').trim().toLowerCase()
    switch (code) {
        case 'rpc_timeout':
            return 'timeout'
        case 'rpc_execution':
            return 'rpc_execution'
        case 'rpc_tunnel':
            return 'rpc_tunnel'
        case 'rpc_shutdown':
            return 'rpc_shutdown'
        case 'rpc_error':
            return 'rpc_error'
        case 'client_not_found':
            return 'client_not_found'
        case 'not_found':
            return 'not_found'
        case 'managed_config_revision_conflict':
            return 'revision_conflict'
        case 'managed_config_ownership_conflict':
            return 'ownership_conflict'
        case 'delete_managed_by_console':
            return 'delete_managed_by_console'
        // GUI `save_network_config` gate and the console `ReportNetworkConfig`
        // authority use two codes for the same machine-level lock.
        case 'edit_locked':
        case 'edit_locked_by_console':
            return 'edit_locked_by_console'
        case 'managed_config_invalid':
            return 'validation'
        // `restful/auth.rs` emits this exact code; without it the message
        // fallback below never matches "Not authenticated" and the raw English
        // string leaks into the UI.
        case 'unauthorized':
            return 'unauthorized'
        case 'db_error':
            return 'db_error'
        case 'internal_error':
        case 'auth_error':
            return 'internal_error'
        default:
            break
    }

    const message = payload.message
    if (/timeout|Elapsed\(\(\)\)|deadline has elapsed|timed?\s*out/i.test(message)) {
        return 'timeout'
    }
    if (/tunnel error|tunnel (closed|disconnected|reset)/i.test(message)) {
        return 'rpc_tunnel'
    }
    if (/\bshutdown\b/i.test(message)) {
        return 'rpc_shutdown'
    }
    if (/^rust error:|^execution error:|rpc error:/i.test(message)) {
        return 'rpc_execution'
    }
    if (/client not found/i.test(message)) {
        return 'client_not_found'
    }
    if (/unauthorized|not authenticated|not logged in|no such user/i.test(message)) {
        return 'unauthorized'
    }
    if (/revision conflict|config revision/i.test(message)) {
        return 'revision_conflict'
    }
    if (/ownership conflict/i.test(message)) {
        return 'ownership_conflict'
    }
    // Exact code or `delete_managed_by_console: …` (FFI). Do not match mid-sentence.
    if (/^delete_managed_by_console(?:\b|:)/i.test(message.trim())) {
        return 'delete_managed_by_console'
    }
    // Same shape for the GUI-side edit gate (`save_network_config` returns the
    // bare code; the console-side authority returns `edit_locked` over RPC).
    if (/^edit_locked_by_console(?:\b|:)/i.test(message.trim())) {
        return 'edit_locked_by_console'
    }
    if (/^edit_locked(?:\b|:)/i.test(message.trim())) {
        return 'edit_locked_by_console'
    }
    return 'unknown'
}

const API_ERROR_I18N_KEYS: Record<Exclude<ApiErrorKind, 'unknown' | 'validation'>, string> = {
    timeout: 'web.device_management.error_timeout',
    client_not_found: 'web.device_management.error_device_offline',
    not_found: 'web.device_management.error_not_found',
    revision_conflict: 'web.device_management.error_revision_conflict',
    ownership_conflict: 'web.device_management.error_ownership_conflict',
    delete_managed_by_console: 'web.device_management.delete_managed_by_console',
    // Code is `edit_locked_by_console`; key stays `edit_managed_by_console`
    // (console-owned wording, shared with the read-only editor tooltip).
    edit_locked_by_console: 'web.device_management.edit_managed_by_console',
    unauthorized: 'web.device_management.error_unauthorized',
    db_error: 'web.device_management.error_db',
    internal_error: 'web.device_management.error_internal',
    rpc_execution: 'web.device_management.error_rpc_execution',
    rpc_tunnel: 'web.device_management.error_rpc_tunnel',
    rpc_shutdown: 'web.device_management.error_rpc_shutdown',
    rpc_error: 'web.device_management.error_rpc',
}

/**
 * Delete failures where the console DB row is still present (device-first order)
 * and the operator should retry — residue doc P0-2.
 */
export function isRetryableDeleteApiError(kind: ApiErrorKind): boolean {
    switch (kind) {
        case 'timeout':
        case 'client_not_found':
        case 'rpc_tunnel':
        case 'rpc_shutdown':
        case 'rpc_error':
        case 'db_error':
            return true
        default:
            return false
    }
}

/** Map API/RPC failures to localized, actionable copy for toasts. */
export function formatApiErrorDetail(
    error: unknown,
    t: (key: string) => string,
): string {
    const payload = extractApiErrorPayload(error)
    const kind = classifyApiError(payload)
    // Prefer server validation text (already actionable); fall back to i18n.
    if (kind === 'validation') {
        return (
            payload.message.trim()
            || t('web.device_management.error_validation')
        )
    }
    if (kind !== 'unknown') {
        return t(API_ERROR_I18N_KEYS[kind])
    }
    return payload.message.trim() || t('web.device_management.error_unknown')
}

export function StrToUuid(uuid: string): UUID {
    const hex = uuid.replace(/-/g, '');
    if (!/^[0-9a-fA-F]{32}$/.test(hex)) {
        throw new Error(`Invalid UUID: ${uuid}`);
    }

    return {
        part1: Number.parseInt(hex.slice(0, 8), 16),
        part2: Number.parseInt(hex.slice(8, 16), 16),
        part3: Number.parseInt(hex.slice(16, 24), 16),
        part4: Number.parseInt(hex.slice(24, 32), 16),
    };
}

export interface Location {
    country: string | undefined;
    city: string | undefined;
    region: string | undefined;
}

export interface DeviceInfo {
    /** Display name shown in the console (alias or reported hostname). */
    hostname: string;
    /** Hostname reported by the client heartbeat / archive. */
    reported_hostname?: string;
    /** Explicit console alias when set; empty/undefined means no alias. */
    display_name?: string;
    /** Display form of the config-server address (host:port). */
    public_ip: string;
    /** Original machine client_url (e.g. wss://host/__et_ws/token); tooltip / search haystack. */
    client_url?: string;
    running_network_count: number;
    report_time: string;
    easytier_version: string;
    running_network_instances?: Array<string>;
    machine_id: string;
    location: Location | undefined;
    /** True when present in live `list_machines`; false for archive-only offline rows. */
    online?: boolean;
    /** Heartbeat `DeviceOsInfo.os_type` (e.g. windows, linux, android). */
    os_type?: string;
    /** Heartbeat B6 phase-2 OS wiring signal; unset on older clients. */
    magic_dns_os_wired?: boolean | null;
    /** Machine-level client-edit lock (devices.local_edit_locked). */
    local_edit_locked?: boolean;
}

/** Archive row from `/api/v1/devices` (offline devices + display aliases). */
export interface DeviceArchiveRow {
    device_id: string;
    hostname: string;
    display_name?: string;
    /** Machine-level client-edit lock (devices.local_edit_locked). */
    local_edit_locked?: boolean;
    last_easytier_version?: string;
    last_client_url?: string;
    last_seen_at?: number;
}

/** Split a machine client_url into display (host:port) and raw URL. */
export function connectionAddrFields(raw: string | null | undefined): {
    public_ip: string
    client_url: string
} {
    const client_url = raw ?? ''
    return {
        client_url,
        public_ip: formatClientUrl(client_url) || client_url,
    }
}

export function connectionAddrHaystack(info: Pick<DeviceInfo, 'public_ip' | 'client_url'>): string {
    return [info.public_ip, info.client_url].filter(Boolean).join(' ')
}

export function buildDeviceInfo(device: any): DeviceInfo {
    const runningInstances = device.info?.running_network_instances ?? [];
    const reported = device.info?.hostname ?? '';
    const addr = connectionAddrFields(device.client_url);
    let dev_info: DeviceInfo = {
        hostname: reported,
        reported_hostname: reported,
        public_ip: addr.public_ip,
        client_url: addr.client_url,
        running_network_instances: runningInstances.map((instance: any) => UuidToStr(instance)),
        running_network_count: runningInstances.length,
        report_time: device.info?.report_time ?? '',
        // Keep a string so template `.split` never throws on missing heartbeat fields.
        easytier_version: device.info?.easytier_version ?? '',
        os_type: device.info?.device_os?.os_type ?? '',
        magic_dns_os_wired: device.info?.magic_dns_os_wired ?? null,
        machine_id: UuidToStr(device.info?.machine_id),
        location: device.location,
        online: true,
    };

    return dev_info;
}

function archiveDisplayName(row: DeviceArchiveRow | undefined): string {
    return (row?.display_name ?? '').trim();
}

/**
 * Merge online `list_machines` results with `/devices` archive:
 * - overlay `display_name` onto online devices
 * - append offline archive rows not currently connected
 */
export function mergeDevicesWithArchive(
    online: DeviceInfo[],
    archived: DeviceArchiveRow[] | null | undefined,
): DeviceInfo[] {
    const archiveById = new Map<string, DeviceArchiveRow>();
    for (const row of archived || []) {
        if (row?.device_id) {
            archiveById.set(row.device_id, row);
        }
    }

    const devices: DeviceInfo[] = [];
    const seen = new Set<string>();

    for (const info of online) {
        const machineId = info.machine_id;
        if (machineId) {
            seen.add(machineId);
        }
        const alias = archiveDisplayName(archiveById.get(machineId));
        const reported = info.reported_hostname || info.hostname;
        devices.push({
            ...info,
            reported_hostname: reported,
            display_name: alias || undefined,
            hostname: alias || reported,
            local_edit_locked: archiveById.get(machineId)?.local_edit_locked ?? false,
            online: true,
        });
    }

    for (const row of archived || []) {
        if (!row?.device_id || seen.has(row.device_id)) {
            continue;
        }
        const reported = row.hostname || row.device_id;
        const alias = archiveDisplayName(row);
        // Skip stub rows created only for rename before any heartbeat (empty hostname).
        if (!row.hostname && !alias) {
            continue;
        }
        const addr = connectionAddrFields(row.last_client_url);
        devices.push({
            hostname: alias || reported,
            reported_hostname: reported,
            display_name: alias || undefined,
            local_edit_locked: row.local_edit_locked ?? false,
            public_ip: addr.public_ip,
            client_url: addr.client_url,
            running_network_count: 0,
            report_time: row.last_seen_at ? String(row.last_seen_at) : '',
            easytier_version: row.last_easytier_version || '',
            running_network_instances: [],
            machine_id: row.device_id,
            location: undefined,
            online: false,
        });
    }

    return devices;
}

// write a class to run a function periodically and can be stopped by calling stop(), use setTimeout to trigger the function
export class PeriodicTask {
    private interval: number;
    private task: (() => Promise<void>) | undefined;
    private timer: any;

    constructor(task: () => Promise<void>, interval: number) {
        this.interval = interval;
        this.task = task;
    }

    _runTaskHelper(nextInterval: number) {
        this.timer = setTimeout(async () => {
            if (this.task) {
                // 页面切到后台时不发请求，避免隐藏标签页积压请求、回到前台时集中爆发
                if (typeof document !== 'undefined' && document.hidden) {
                    this._runTaskHelper(this.interval);
                    return;
                }
                await this.task();
                this._runTaskHelper(this.interval);
            }
        }, nextInterval);
    }

    start() {
        this._runTaskHelper(0);
    }

    stop() {
        this.task = undefined;
        clearTimeout(this.timer);
    }
}
