import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

import { releaseAssetNames } from './release-artifacts.mjs';

export const REQUIRED_PLATFORMS = [
  'darwin-aarch64',
  'darwin-aarch64-app',
  'linux-x86_64',
  'linux-x86_64-appimage',
  'linux-x86_64-deb',
  'linux-x86_64-rpm',
  'windows-x86_64',
  'windows-x86_64-msi',
  'windows-x86_64-nsis',
];

function requireObject(value, label) {
  if (value === null || typeof value !== 'object' || Array.isArray(value)) {
    throw new Error(`${label} must be a JSON object`);
  }
}

function assetIdFromUpdaterUrl(url) {
  const match = url.match(/\/releases\/assets\/(\d+)(?:$|[?#])/);
  return match ? Number(match[1]) : null;
}

export function rewriteUpdaterManifestUrls(manifest, release) {
  requireObject(manifest, 'Updater manifest');
  requireObject(manifest.platforms, 'manifest.platforms');
  requireObject(release, 'Release metadata');
  if (!Array.isArray(release.assets)) {
    throw new Error('release.assets must be an array');
  }

  const assetsById = new Map(release.assets.map((asset) => [asset.id, asset]));
  const assetsByUrl = new Map(release.assets.map((asset) => [asset.browser_download_url, asset]));
  for (const [platform, entry] of Object.entries(manifest.platforms)) {
    requireObject(entry, `manifest.platforms.${platform}`);
    if (typeof entry.url !== 'string') {
      throw new Error(`${platform}.url must be a string`);
    }
    const assetId = assetIdFromUpdaterUrl(entry.url);
    const asset = (assetId === null ? null : assetsById.get(assetId)) ?? assetsByUrl.get(entry.url);
    if (!asset || typeof asset.browser_download_url !== 'string') {
      throw new Error(`${platform}.url does not reference an asset in this release`);
    }
    entry.url = asset.browser_download_url;
  }
  return manifest;
}

export function expectedPlatformAsset(platform, version) {
  switch (platform) {
    case 'darwin-aarch64':
    case 'darwin-aarch64-app':
      return 'Odometer.app.tar.gz';
    case 'linux-x86_64':
    case 'linux-x86_64-appimage':
      return `Odometer_${version}_amd64.AppImage`;
    case 'linux-x86_64-deb':
      return `Odometer_${version}_amd64.deb`;
    case 'linux-x86_64-rpm':
      return `Odometer-${version}-1.x86_64.rpm`;
    case 'windows-x86_64':
    case 'windows-x86_64-msi':
      return `Odometer_${version}_x64_en-US.msi`;
    case 'windows-x86_64-nsis':
      return `Odometer_${version}_x64-setup.exe`;
    default:
      throw new Error(`Unsupported updater platform: ${platform}`);
  }
}

const ED25519_SPKI_PREFIX = Buffer.from('302a300506032b6570032100', 'hex');

function parseMinisignPublicKey(pubkeyBase64) {
  const lines = Buffer.from(pubkeyBase64, 'base64').toString('utf8').trimEnd().split(/\r?\n/);
  if (lines.length < 2) {
    throw new Error('Invalid minisign public key format');
  }
  const raw = Buffer.from(lines[1].trim(), 'base64');
  if (raw.length !== 42 || raw.subarray(0, 2).toString('ascii') !== 'Ed') {
    throw new Error('Unsupported minisign public key algorithm or length');
  }
  const keyId = raw.subarray(2, 10);
  const publicKey = crypto.createPublicKey({
    key: Buffer.concat([ED25519_SPKI_PREFIX, raw.subarray(10, 42)]),
    format: 'der',
    type: 'spki',
  });
  return { keyId, publicKey };
}

function verifyMinisignTrustedComment(platform, signatureBase64, parsedPubkey) {
  const lines = Buffer.from(signatureBase64, 'base64').toString('utf8').trimEnd().split(/\r?\n/);
  if (lines.length < 4 || !lines[2].startsWith('trusted comment: ')) {
    throw new Error(`${platform}.signature is not a valid 4-line minisign signature`);
  }
  const sigRaw = Buffer.from(lines[1].trim(), 'base64');
  const alg = sigRaw.subarray(0, 2).toString('ascii');
  if (sigRaw.length !== 74 || (alg !== 'Ed' && alg !== 'ED')) {
    throw new Error(`${platform}.signature has an unsupported minisign algorithm or length`);
  }
  const sigKeyId = sigRaw.subarray(2, 10);
  if (!sigKeyId.equals(parsedPubkey.keyId)) {
    throw new Error(`${platform}.signature key ID does not match configured updater pubkey`);
  }
  const fileSig = sigRaw.subarray(10, 74);
  const commentBody = lines[2].slice('trusted comment: '.length);
  const globalSig = Buffer.from(lines[3].trim(), 'base64');
  if (globalSig.length !== 64) {
    throw new Error(`${platform}.signature global signature length is invalid`);
  }
  const payload = Buffer.concat([fileSig, Buffer.from(commentBody, 'utf8')]);
  if (!crypto.verify(null, payload, parsedPubkey.publicKey, globalSig)) {
    throw new Error(`${platform}.signature trusted comment failed Ed25519 verification`);
  }
}

export function validateUpdaterManifest(manifest, release, expectedVersion, expectedSha, options = {}) {
  const { expectedRepository = null, pubkey = null } = options;
  const parsedPubkey = pubkey ? parseMinisignPublicKey(pubkey) : null;
  requireObject(manifest, 'Updater manifest');
  requireObject(release, 'Release metadata');

  if (manifest.version !== expectedVersion) {
    throw new Error(`manifest.version must equal ${expectedVersion}`);
  }
  if (typeof manifest.notes !== 'string' || manifest.notes.trim() === '') {
    throw new Error('manifest.notes must be a non-empty string');
  }
  if (manifest.notes.includes('<!-- Fill in release notes before publishing. -->')) {
    throw new Error('manifest.notes must not contain the release-notes placeholder');
  }
  if (manifest.pub_date !== undefined && manifest.pub_date !== null) {
    if (typeof manifest.pub_date !== 'string' || !/^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$/.test(manifest.pub_date)) {
      throw new Error('manifest.pub_date must be an RFC 3339 string or null');
    }
  }

  if (release.tag_name !== `v${expectedVersion}`) {
    throw new Error(`release.tag_name must equal v${expectedVersion}`);
  }
  if (release.draft !== true || release.immutable === true) {
    throw new Error('release must remain a mutable draft during validation');
  }
  if (release.target_commitish !== expectedSha) {
    throw new Error(`release.target_commitish must equal ${expectedSha}`);
  }
  if (!Array.isArray(release.assets)) {
    throw new Error('release.assets must be an array');
  }

  const expectedNames = releaseAssetNames(expectedVersion);
  const actualNames = release.assets.map((asset) => asset.name);
  const missing = expectedNames.filter((name) => !actualNames.includes(name));
  const unexpected = actualNames.filter((name) => !expectedNames.includes(name));
  if (missing.length || unexpected.length || new Set(actualNames).size !== actualNames.length) {
    throw new Error(`release asset set mismatch; missing=[${missing.join(', ')}] unexpected=[${unexpected.join(', ')}]`);
  }

  for (const asset of release.assets) {
    requireObject(asset, `Asset ${asset?.name ?? '<unknown>'}`);
    if (!Number.isInteger(asset.id) || typeof asset.browser_download_url !== 'string') {
      throw new Error(`asset ${asset.name} is missing its id or download URL`);
    }
    if (typeof asset.digest !== 'string' || !/^sha256:[0-9a-f]{64}$/.test(asset.digest)) {
      throw new Error(`asset ${asset.name} is missing a SHA-256 digest`);
    }
    if (!Number.isInteger(asset.size) || asset.size <= 0) {
      throw new Error(`asset ${asset.name} must be non-empty`);
    }
  }

  requireObject(manifest.platforms, 'manifest.platforms');
  const platformNames = Object.keys(manifest.platforms);
  const missingPlatforms = REQUIRED_PLATFORMS.filter((name) => !platformNames.includes(name));
  const unexpectedPlatforms = platformNames.filter((name) => !REQUIRED_PLATFORMS.includes(name));
  if (missingPlatforms.length || unexpectedPlatforms.length) {
    throw new Error(`updater platform set mismatch; missing=[${missingPlatforms.join(', ')}] unexpected=[${unexpectedPlatforms.join(', ')}]`);
  }

  const assetNames = new Set(release.assets.map((asset) => asset.name));
  for (const [platform, entry] of Object.entries(manifest.platforms)) {
    requireObject(entry, `manifest.platforms.${platform}`);
    if (typeof entry.signature !== 'string' || entry.signature.trim() === '') {
      throw new Error(`${platform}.signature must be a non-empty string`);
    }
    // Match the updater's version field parser, and cryptographically verify
    // the minisign trusted-comment global signature whenever `pubkey` is given.
    const comment = Buffer.from(entry.signature, 'base64').toString('utf8').split(/\r?\n/)[2];
    const signedVersion = comment?.startsWith('trusted comment: ')
      ? comment.slice('trusted comment: '.length).split('\t').find((field) => field.startsWith('version:'))?.slice('version:'.length)
      : undefined;
    if (signedVersion !== expectedVersion) {
      throw new Error(`${platform}.signature must contain signed version ${expectedVersion}`);
    }
    if (parsedPubkey) {
      verifyMinisignTrustedComment(platform, entry.signature, parsedPubkey);
    }
    if (typeof entry.url !== 'string') {
      throw new Error(`${platform}.url must be a string`);
    }
    let parsed;
    try {
      parsed = new URL(entry.url);
    } catch {
      throw new Error(`${platform}.url must be an absolute URL`);
    }
    if (parsed.protocol !== 'https:') {
      throw new Error(`${platform}.url must use HTTPS`);
    }
    const expectedAsset = expectedPlatformAsset(platform, expectedVersion);
    const encodedTag = encodeURIComponent(release.tag_name);
    const encodedAsset = encodeURIComponent(expectedAsset);
    if (expectedRepository) {
      const expectedPath = `/${expectedRepository}/releases/download/${encodedTag}/${encodedAsset}`;
      if (parsed.hostname !== 'github.com' || parsed.pathname !== expectedPath) {
        throw new Error(`${platform}.url must match ${expectedPath} on github.com`);
      }
    } else if (
      parsed.hostname !== 'github.com'
      || !new RegExp(`^/[^/]+/[^/]+/releases/download/${encodedTag.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}/[^/]+$`).test(parsed.pathname)
    ) {
      throw new Error(`${platform}.url must use a public GitHub release download URL`);
    }
    const assetName = decodeURIComponent(parsed.pathname.split('/').at(-1) ?? '');
    if (assetName !== expectedAsset) {
      throw new Error(`${platform}.url must reference ${expectedAsset}, got ${assetName}`);
    }
    if (!assetNames.has(assetName)) {
      throw new Error(`${platform}.url does not reference an asset in this release`);
    }
  }
}

function readJson(path) {
  return JSON.parse(fs.readFileSync(path, 'utf8'));
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [manifestPath, releasePath, expectedVersion, expectedSha, mode] = process.argv.slice(2);
  if (!manifestPath || !releasePath || !expectedVersion || !expectedSha) {
    console.error('Usage: node scripts/validate-updater-manifest.mjs <latest.json> <release.json> <version> <sha>');
    process.exit(2);
  }
  try {
    const manifest = readJson(manifestPath);
    const release = readJson(releasePath);
    if (mode === '--rewrite') {
      rewriteUpdaterManifestUrls(manifest, release);
      fs.writeFileSync(manifestPath, `${JSON.stringify(manifest, null, 2)}\n`, 'utf8');
    } else if (mode !== undefined) {
      throw new Error(`Unknown mode: ${mode}`);
    }
    const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
    const tauriConf = readJson(path.join(repoRoot, 'src-tauri', 'tauri.conf.json'));
    const expectedRepository = process.env.GITHUB_REPOSITORY || 'ekalb81/agent-odometer';
    const pubkey = tauriConf?.plugins?.updater?.pubkey ?? null;
    if (!pubkey) {
      throw new Error('src-tauri/tauri.conf.json is missing plugins.updater.pubkey');
    }
    validateUpdaterManifest(manifest, release, expectedVersion, expectedSha, { expectedRepository, pubkey });
    console.log(`Validated v${expectedVersion} updater manifest and release assets.`);
  } catch (error) {
    console.error(`Updater manifest validation failed: ${error.message}`);
    process.exit(1);
  }
}
