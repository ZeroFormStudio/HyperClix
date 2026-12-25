import type { BleDeviceDto, DeviceEndpointDto } from './api';

export interface DiscoveredDevice {
  key: string;
  name: string;
  lan: DeviceEndpointDto | null;
  ble: BleDeviceDto | null;
  sameAccount: boolean;
}

function normalizeDeviceName(name: string | null | undefined): string {
  return (name ?? '').trim().toLowerCase();
}

function isIpLike(text: string): boolean {
  return /^\d{1,3}(\.\d{1,3}){3}$/.test(text.trim());
}

const textEncoder = new TextEncoder();

function utf8ByteLength(str: string): number {
  return textEncoder.encode(str).length;
}

function extractInstanceShortId(instance?: string | null): string | null {
  if (!instance) return null;
  const label = instance.trim().split('.')[0]?.toLowerCase() ?? '';
  return /^[0-9a-f]{8}$/.test(label) ? label : null;
}

function deviceTypesCompatible(lanType?: number | null, bleType?: number | null): boolean {
  return lanType == null || bleType == null || lanType === bleType;
}

/**
 * Merge concurrent LAN mDNS and BLE scan results into a single deduplicated device list.
 * Devices reachable directly over LAN sort first; when both LAN and BLE represent the
 * same phone, they collapse into one card that prefers direct LAN and keeps BLE as fallback.
 */
export function mergeDiscoveredDevices(
  lanDevices: DeviceEndpointDto[],
  bleDevices: BleDeviceDto[],
): DiscoveredDevice[] {
  const entries: DiscoveredDevice[] = lanDevices.map((lan) => ({
    key: `lan:${lan.ip}:${lan.port}`,
    name: lan.name?.trim() || lan.ip,
    lan,
    ble: null,
    sameAccount: false,
  }));

  const sortedBle = [...bleDevices].sort((a, b) => {
    const aSame = a.same_account === true ? 1 : 0;
    const bSame = b.same_account === true ? 1 : 0;
    if (aSame !== bSame) return bSame - aSame;
    return (b.rssi ?? -120) - (a.rssi ?? -120);
  });

  const sameAccountBleCount = sortedBle.filter((b) => b.same_account === true).length;

  for (const ble of sortedBle) {
    const bleNorm = normalizeDeviceName(ble.name);
    const bleBytes = utf8ByteLength(ble.name?.trim() ?? '');
    const bleAdvId = ble.advertising_id?.trim().toLowerCase() || null;

    // Tier 1: Match by advertising_id == mDNS 8-hex instance short ID
    let matched = bleAdvId
      ? entries.find(
          (entry) =>
            entry.ble === null &&
            entry.lan !== null &&
            deviceTypesCompatible(entry.lan.device_type, ble.device_type) &&
            extractInstanceShortId(entry.lan.instance) === bleAdvId,
        )
      : undefined;

    // Tier 2: Exact normalized name match
    if (!matched && bleNorm) {
      matched = entries.find((entry) => {
        if (entry.ble !== null || !entry.lan) return false;
        const lanNorm = normalizeDeviceName(entry.lan.name);
        return (
          Boolean(lanNorm && !isIpLike(lanNorm) && bleNorm === lanNorm) &&
          deviceTypesCompatible(entry.lan.device_type, ble.device_type)
        );
      });
    }

    // Tier 3: Unambiguous BLE 15-byte UTF-8 truncation prefix match
    if (!matched && bleNorm && bleBytes <= 15 && (bleBytes >= 12 || (bleBytes >= 6 && ble.same_account === true))) {
      const prefixMatches = entries.filter((entry) => {
        if (entry.ble !== null || !entry.lan) return false;
        const lanRaw = entry.lan.name?.trim() ?? '';
        const lanNorm = normalizeDeviceName(lanRaw);
        return (
          Boolean(lanNorm && !isIpLike(lanNorm)) &&
          deviceTypesCompatible(entry.lan.device_type, ble.device_type) &&
          lanNorm.startsWith(bleNorm) &&
          utf8ByteLength(lanRaw) > bleBytes
        );
      });
      if (prefixMatches.length === 1) {
        matched = prefixMatches[0];
      }
    }

    // Tier 4: Single LAN + single same-account BLE phone with generic/empty display name
    if (
      !matched &&
      entries.length === 1 &&
      entries[0].ble === null &&
      ble.same_account === true &&
      sameAccountBleCount === 1
    ) {
      const lanNorm = normalizeDeviceName(entries[0].lan?.name);
      if (!bleNorm || !lanNorm || isIpLike(lanNorm)) {
        matched = entries[0];
      }
    }

    if (matched) {
      matched.ble = ble;
      matched.sameAccount = ble.same_account === true;
      const bleTrimmed = ble.name?.trim() ?? '';
      const curTrimmed = matched.name.trim();
      if (
        bleTrimmed &&
        (!curTrimmed || isIpLike(curTrimmed) || bleTrimmed.length > curTrimmed.length)
      ) {
        matched.name = bleTrimmed;
      }
    } else {
      entries.push({
        key: `ble:${ble.address.trim().toUpperCase()}`,
        name: ble.name || ble.address,
        lan: null,
        ble,
        sameAccount: ble.same_account === true,
      });
    }
  }

  return entries.sort((a, b) => {
    const aLan = a.lan ? 1 : 0;
    const bLan = b.lan ? 1 : 0;
    if (aLan !== bLan) return bLan - aLan;
    const aSame = a.sameAccount ? 1 : 0;
    const bSame = b.sameAccount ? 1 : 0;
    if (aSame !== bSame) return bSame - aSame;
    return (b.ble?.rssi ?? -120) - (a.ble?.rssi ?? -120);
  });
}
