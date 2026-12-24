<script setup lang="ts">
import type { ConfigServerScheme } from 'easytier-frontend-lib'
import type { Mode, NormalMode, RemoteMode, ServiceMode, WebClientConfig } from '~/composables/mode'
import { appConfigDir, appLogDir, join } from '@tauri-apps/api/path'
import {
  buildConfigServerUrl,
  CONFIG_SERVER_DEFAULT_SCHEME,
  CONFIG_SERVER_SCHEMES,
  defaultPortForScheme,
  parseConfigServerUrl,
} from 'easytier-frontend-lib'
import { computed, onMounted, ref, watch } from 'vue'
import { loadFileLogLevel } from '~/composables/mode'

const props = defineProps<{
  /** Android: only Normal mode is available (no service/remote). */
  normalModeOnly?: boolean
  configServerStatusLabel?: string
  configServerStatusSeverity?: string
  /** Dial / probe failure — shown as an error Message. */
  configServerLastError?: string
  /** In-progress handshake phase — shown as info, never as error. */
  configServerConnectingDetail?: string
}>()

const { t } = useI18n()

const model = defineModel<Mode>({ required: true })

const defaultConfigDir = ref('')
const defaultLogDir = ref('')

const showConfigServer = computed(() => model.value.mode === 'normal' || model.value.mode === 'service')

const configServerUrl = computed({
  get: () => {
    if (model.value.mode === 'normal' || model.value.mode === 'service')
      return model.value.config_server_url ?? ''
    return ''
  },
  set: (value: string) => {
    if (model.value.mode === 'normal' || model.value.mode === 'service')
      model.value.config_server_url = value || undefined
  },
})

const csScheme = ref<ConfigServerScheme>(CONFIG_SERVER_DEFAULT_SCHEME)
const csHost = ref('')
const csPort = ref('')
const csToken = ref('')
/** Prevent watch feedback when syncing URL ↔ form fields. */
const csSyncing = ref(false)

const configServerSchemeOptions = computed(() => {
  const options = CONFIG_SERVER_SCHEMES.map(value => ({
    label: t(`config-server.scheme_${value}`),
    value,
  }))
  // Keep showing legacy udp only when an existing saved URL still uses it.
  if (csScheme.value === 'udp' && !options.some(o => o.value === csScheme.value)) {
    options.push({
      label: t(`config-server.scheme_${csScheme.value}`),
      value: csScheme.value,
    })
  }
  return options
})

const configServerPortPlaceholder = computed(() => {
  const def = defaultPortForScheme(csScheme.value)
  return def == null
    ? t('config-server.port_placeholder_wss')
    : t('config-server.port_placeholder', { port: def })
})

function applyPartsToForm(url: string) {
  const parts = parseConfigServerUrl(url)
  csSyncing.value = true
  try {
    if (!parts) {
      csScheme.value = CONFIG_SERVER_DEFAULT_SCHEME
      csHost.value = ''
      csPort.value = ''
      csToken.value = ''
      // Drop removed / unusable schemes (e.g. tcp://host:22020) so save cannot
      // keep a dead config-server endpoint.
      if (url.trim())
        configServerUrl.value = ''
      return
    }
    csScheme.value = parts.scheme
    csHost.value = parts.host
    csPort.value = parts.port
    csToken.value = parts.token
  }
  finally {
    csSyncing.value = false
  }
}

function rebuildConfigServerUrlFromForm() {
  if (csSyncing.value)
    return
  if (!csHost.value.trim() && !csToken.value.trim()) {
    configServerUrl.value = ''
    return
  }
  const built = buildConfigServerUrl({
    scheme: csScheme.value,
    host: csHost.value,
    port: csPort.value,
    token: csToken.value,
  })
  // Clear the stored URL when fields are only partially filled, so saving
  // never keeps the previous (stale) endpoint.
  configServerUrl.value = built ?? ''
}

function onConfigServerHostBlur() {
  const raw = csHost.value.trim()
  if (!raw.includes('://'))
    return
  const parts = parseConfigServerUrl(raw)
  if (!parts)
    return
  csSyncing.value = true
  try {
    csScheme.value = parts.scheme
    csHost.value = parts.host
    csPort.value = parts.port
    csToken.value = parts.token || csToken.value
  }
  finally {
    csSyncing.value = false
  }
  rebuildConfigServerUrlFromForm()
}

watch(configServerUrl, (url) => {
  if (csSyncing.value)
    return
  const built = buildConfigServerUrl({
    scheme: csScheme.value,
    host: csHost.value,
    port: csPort.value,
    token: csToken.value,
  })
  if ((built || '') === (url || ''))
    return
  applyPartsToForm(url || '')
}, { immediate: true })

watch([csScheme, csHost, csPort, csToken], () => {
  rebuildConfigServerUrlFromForm()
})

const configServerSecureMode = computed({
  get: () => {
    if (model.value.mode === 'normal' || model.value.mode === 'service')
      return !!model.value.secure_mode
    return false
  },
  set: (value: boolean) => {
    if (model.value.mode === 'normal' || model.value.mode === 'service')
      model.value.secure_mode = value
  },
})

function normalizeRpcListenPort(port: unknown): number {
  // Align with headless ET-core / et-cli default (15888) so `et-cli peer`
  // works without `-p` for the common single-GUI-install case.
  const defaultPort = 15888
  const numericPort = typeof port === 'number' ? port : Number.parseInt(String(port ?? ''), 10)
  if (Number.isNaN(numericPort))
    return defaultPort
  return Math.min(65535, Math.max(1, Math.floor(numericPort)))
}

onMounted(async () => {
  defaultConfigDir.value = await join(await appConfigDir(), 'config.d')
  defaultLogDir.value = await appLogDir()

  // the mode watch may have run before these defaults resolved (e.g. when the
  // dialog is opened with service mode preselected), leaving the fields empty.
  if (model.value.mode === 'service') {
    const serviceModel = model.value as ServiceMode
    serviceModel.config_dir = serviceModel.config_dir || defaultConfigDir.value
    serviceModel.file_log_dir = serviceModel.file_log_dir || defaultLogDir.value
    serviceModel.file_log_level = loadFileLogLevel()
  }
})

const modeOptions = computed(() => {
  const options = [
    { label: t('mode.normal'), value: 'normal' },
    { label: t('mode.service'), value: 'service' },
    { label: t('mode.remote'), value: 'remote' },
  ]
  if (props.normalModeOnly)
    return options.filter(option => option.value === 'normal')
  return options
})

const modeDescription = computed(() => {
  switch (model.value.mode) {
    case 'service':
      return t('mode.service_description')
    case 'remote':
      return t('mode.remote_description')
    default:
      return t('mode.normal_description')
  }
})

const normalMode = computed({
  get: () => model.value.mode === 'normal' ? model.value as NormalMode : undefined,
  set: (value) => {
    if (value) {
      model.value = value
    }
  },
})

const rpcListenOptions = computed(() => [
  { label: t('web.common.disable'), value: false },
  { label: t('web.common.enable'), value: true },
])

const rpcListenEnabled = computed<boolean>({
  get: () => !!normalMode.value?.enable_rpc_port_listen,
  set: (value) => {
    if (!normalMode.value)
      return
    normalMode.value.enable_rpc_port_listen = value
  },
})

const rpcListenPort = computed<string>({
  get: () => String(normalMode.value?.rpc_listen_port ?? 15888),
  set: (value) => {
    if (!normalMode.value)
      return
    const trimmed = value.trim()
    if (trimmed === '')
      return
    if (!/^\d+$/.test(trimmed))
      return
    normalMode.value.rpc_listen_port = Number.parseInt(trimmed, 10)
  },
})

const serviceMode = computed({
  get: () => model.value.mode === 'service' ? model.value as ServiceMode : undefined,
  set: (value) => {
    if (value) {
      model.value = value
    }
  },
})

/** Long help for the config-server section (? tip); service mode appends service_hint. */
const configServerHelpTooltip = computed(() => {
  const parts = [t('config-server.description').trim()]
  if (serviceMode.value)
    parts.push(t('config-server.service_hint').trim())
  return parts.join('\n\n')
})

const remoteMode = computed({
  get: () => model.value.mode === 'remote' ? model.value as RemoteMode : undefined,
  set: (value) => {
    if (value) {
      model.value = value
    }
  },
})

watch(() => [
  normalMode.value?.enable_rpc_port_listen,
  normalMode.value?.rpc_listen_port,
  normalMode.value?.rpc_listen_all_interfaces,
], ([enabled, port, _listenAll]) => {
  if (!normalMode.value)
    return

  if (!enabled) {
    normalMode.value.rpc_portal = undefined
    return
  }

  const normalizedPort = normalizeRpcListenPort(port)
  if (normalMode.value.rpc_listen_port !== normalizedPort)
    normalMode.value.rpc_listen_port = normalizedPort

  const host = normalMode.value.rpc_listen_all_interfaces ? '0.0.0.0' : '127.0.0.1'
  const desiredPortal = `tcp://${host}:${normalizedPort}`
  if (normalMode.value.rpc_portal !== desiredPortal)
    normalMode.value.rpc_portal = desiredPortal
}, { immediate: true })

const rpcListenAllInterfaces = computed<boolean>({
  get: () => !!normalMode.value?.rpc_listen_all_interfaces,
  set: (value) => {
    if (!normalMode.value)
      return
    normalMode.value.rpc_listen_all_interfaces = value
  },
})

watch(() => model.value.mode, async (newMode, oldMode) => {
  if (props.normalModeOnly && newMode !== 'normal') {
    model.value = {
      ...(model.value.mode === 'normal' || model.value.mode === 'service'
        ? {
            config_server_url: (model.value as WebClientConfig).config_server_url,
            secure_mode: (model.value as WebClientConfig).secure_mode,
          }
        : {}),
      mode: 'normal',
    }
    return
  }

  if (newMode === oldMode)
    return

  const oldModelValue = { ...model.value }

  const prevConfigServerUrl = (oldModelValue as WebClientConfig).config_server_url
  const prevSecureMode = (oldModelValue as WebClientConfig).secure_mode

  if (newMode === 'normal') {
    const portal = normalMode.value?.rpc_portal?.trim()
    model.value = {
      ...oldModelValue,
      rpc_portal: portal || undefined,
      enable_rpc_port_listen: normalMode.value?.enable_rpc_port_listen,
      rpc_listen_port: normalMode.value?.rpc_listen_port,
      rpc_listen_all_interfaces: normalMode.value?.rpc_listen_all_interfaces,
      config_server_url: prevConfigServerUrl,
      secure_mode: !!prevSecureMode,
      mode: 'normal',
    }
  }
  else if (newMode === 'service') {
    model.value = {
      ...oldModelValue,
      mode: 'service',
      config_dir: serviceMode.value?.config_dir || defaultConfigDir.value,
      rpc_portal: serviceMode.value?.rpc_portal || '127.0.0.1:15888',
      // Log level is edited only in the Logging dialog; keep install args in sync.
      file_log_level: loadFileLogLevel(),
      file_log_dir: serviceMode.value?.file_log_dir || defaultLogDir.value,
      config_server_url: prevConfigServerUrl,
      secure_mode: !!prevSecureMode,
    }
  }
  else if (newMode === 'remote') {
    // Keep config_server_* on the editing object so switching tabs before save
    // does not drop them; normalizeEditingMode strips them when remote is saved.
    model.value = {
      ...oldModelValue,
      mode: 'remote',
      remote_rpc_address: remoteMode.value?.remote_rpc_address || 'tcp://127.0.0.1:15888',
    }
  }
}, { immediate: true })
</script>

<template>
  <div class="flex flex-col gap-4">
    <div class="flex items-center gap-2">
      <label for="mode-select" class="shrink-0">{{ t('mode.title') }}</label>
      <Select
        id="mode-select"
        v-model="model.mode"
        :options="modeOptions"
        option-label="label"
        option-value="value"
        class="flex-1"
        :disabled="normalModeOnly"
      />
    </div>

    <div class="text-sm text-gray-500">
      {{ modeDescription }}
    </div>

    <!-- Desktop-only: Android uses in-process RPC and cannot listen on a TCP portal. -->
    <div v-if="normalMode && !normalModeOnly" class="flex flex-col gap-2">
      <div class="flex items-center gap-2">
        <label for="rpc-listen-toggle">{{ t('mode.enable_rpc_tcp_listen') }}</label>
        <SelectButton
          id="rpc-listen-toggle" v-model="rpcListenEnabled" :options="rpcListenOptions" option-label="label"
          option-value="value"
        />
      </div>
      <div v-if="rpcListenEnabled" class="flex flex-col gap-2">
        <div class="flex items-center gap-2">
          <label for="rpc-listen-port">{{ t('mode.rpc_listen_port') }}</label>
          <InputText id="rpc-listen-port" v-model="rpcListenPort" class="flex-1" inputmode="numeric" />
        </div>
        <div class="flex items-center gap-2">
          <label for="rpc-listen-all">{{ t('mode.rpc_listen_all_interfaces') }}</label>
          <i
            v-tooltip.top="t('mode.rpc_listen_all_interfaces_hint')" class="pi pi-question-circle config-help-tip"
            tabindex="0"
            :aria-label="t('mode.rpc_listen_all_interfaces_hint')"
            role="img"
          />
          <SelectButton
            id="rpc-listen-all" v-model="rpcListenAllInterfaces" :options="rpcListenOptions"
            option-label="label" option-value="value"
          />
        </div>
      </div>
    </div>

    <div v-if="serviceMode" class="flex flex-col gap-2">
      <div class="flex items-center gap-2">
        <label for="config-dir">{{ t('mode.config_dir') }}</label>
        <InputText id="config-dir" v-model="serviceMode.config_dir" class="flex-1" />
      </div>
      <div class="flex items-center gap-2">
        <label for="rpc-portal">{{ t('mode.rpc_portal') }}</label>
        <InputText id="rpc-portal" v-model="serviceMode.rpc_portal" class="flex-1" />
      </div>
      <div class="flex items-center gap-2">
        <label for="log-dir">{{ t('mode.log_dir') }}</label>
        <InputText id="log-dir" v-model="serviceMode.file_log_dir" class="flex-1" />
      </div>
    </div>

    <div v-if="remoteMode" class="flex flex-col gap-2">
      <div class="flex items-center gap-2">
        <label for="remote-addr">{{ t('mode.remote_rpc_address') }}</label>
        <InputText id="remote-addr" v-model="remoteMode.remote_rpc_address" class="flex-1" />
      </div>
    </div>

    <div v-if="showConfigServer" class="flex flex-col gap-2 pt-3 mt-1 border-t border-gray-200">
      <div class="flex items-center justify-between gap-2 flex-wrap">
        <div class="flex items-center gap-1">
          <label class="m-0 font-medium">{{ t('config-server.title') }}</label>
          <i
            v-tooltip.top="{
              value: configServerHelpTooltip.replace(/\n/g, '<br>'),
              escape: false,
              class: 'config-server-help-tooltip',
            }"
            class="pi pi-question-circle config-help-tip"
            tabindex="0"
            :aria-label="configServerHelpTooltip"
            role="img"
          />
        </div>
        <Tag
          v-if="configServerStatusLabel" :severity="configServerStatusSeverity || 'secondary'"
          :value="configServerStatusLabel"
        />
      </div>
      <Message v-if="configServerLastError" severity="error" :closable="false" class="mb-0">
        {{ configServerLastError }}
      </Message>
      <Message
        v-else-if="configServerConnectingDetail"
        severity="info"
        :closable="false"
        class="mb-0"
      >
        {{ configServerConnectingDetail }}
      </Message>
      <div class="flex flex-col gap-2">
        <div class="flex items-center gap-2 flex-wrap">
          <label for="config-server-scheme" class="shrink-0">{{ t('config-server.scheme') }}</label>
          <Select
            id="config-server-scheme"
            v-model="csScheme"
            :options="configServerSchemeOptions"
            option-label="label"
            option-value="value"
            class="w-36"
          />
        </div>
        <div class="flex items-center gap-2">
          <label for="config-server-host" class="shrink-0 w-14">{{ t('config-server.host') }}</label>
          <InputText
            id="config-server-host"
            v-model="csHost"
            class="flex-1"
            :placeholder="t('config-server.host_placeholder')"
            @blur="onConfigServerHostBlur"
          />
        </div>
        <div class="flex items-center gap-2">
          <label for="config-server-port" class="shrink-0 w-14">{{ t('config-server.port') }}</label>
          <InputText
            id="config-server-port"
            v-model="csPort"
            class="flex-1"
            inputmode="numeric"
            :placeholder="configServerPortPlaceholder"
          />
        </div>
        <div class="flex items-center gap-2">
          <label for="config-server-token" class="shrink-0 w-14">{{ t('config-server.token') }}</label>
          <InputText
            id="config-server-token"
            v-model="csToken"
            class="flex-1"
            :placeholder="t('config-server.token_placeholder')"
          />
        </div>
        <p v-if="configServerUrl" class="et-meta m-0 break-all">
          <span class="opacity-70">{{ t('config-server.url_preview') }}</span>
          <code class="et-code text-xs">{{ configServerUrl }}</code>
        </p>
      </div>
      <div class="flex items-center gap-2">
        <Checkbox id="config-server-secure" v-model="configServerSecureMode" binary />
        <label for="config-server-secure">{{ t('config-server.secure_mode') }}</label>
        <i
          v-tooltip.top="t('config-server.secure_mode_hint')" class="pi pi-question-circle config-help-tip"
          tabindex="0"
          :aria-label="t('config-server.secure_mode_hint')"
          role="img"
        />
      </div>
    </div>
  </div>
</template>

<style>
/* Teleported PrimeVue tooltip — keep long config-server help readable */
.p-tooltip.config-server-help-tooltip,
.p-tooltip.config-server-help-tooltip .p-tooltip-text {
  max-width: min(22rem, 90vw);
  line-height: 1.45;
  white-space: normal;
}
</style>
