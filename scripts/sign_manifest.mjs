#!/usr/bin/env node
// Signs RemotoControl latest.json canonical payload `version|tag|exe_name|sha256`
// with Ed25519 private key from env `REMOTO_UPDATE_SIGNING_KEY` (64-byte libsodium Base64 or 32-byte seed Base64).

import crypto from 'node:crypto';
import fs from 'node:fs';

const manifestPath = process.argv[2];
if (!manifestPath) {
  console.error('Usage: node scripts/sign_manifest.mjs <path/to/latest.json>');
  process.exit(1);
}

const skB64 = (process.env.REMOTO_UPDATE_SIGNING_KEY || '').trim();
if (!skB64) {
  console.error('ERROR: REMOTO_UPDATE_SIGNING_KEY secret is not set. Refusing to publish unsigned release.');
  process.exit(1);
}

const skBuf = Buffer.from(skB64, 'base64');
if (skBuf.length !== 64 && skBuf.length !== 32) {
  console.error(`ERROR: Expected 32 or 64 byte Ed25519 key, got ${skBuf.length} bytes.`);
  process.exit(1);
}
const seed = skBuf.subarray(0, 32);

// Wrap 32-byte Ed25519 seed in PKCS#8 DER header
const pkcs8Prefix = Buffer.from('302e020100300506032b657004220420', 'hex');
const privateKey = crypto.createPrivateKey({
  key: Buffer.concat([pkcs8Prefix, seed]),
  format: 'der',
  type: 'pkcs8',
});

const raw = fs.readFileSync(manifestPath, 'utf8').replace(/^\uFEFF/, '');
const manifest = JSON.parse(raw);

const payload = `${String(manifest.version || '').trim()}|${String(manifest.tag || '').trim()}|${String(manifest.exe_name || '').trim()}|${String(manifest.sha256 || '').trim().toLowerCase()}`;
const sig = crypto.sign(null, Buffer.from(payload, 'utf8'), privateKey);
manifest.signature = sig.toString('base64');

fs.writeFileSync(manifestPath, JSON.stringify(manifest, null, 2) + '\n', 'utf8');
console.log(`Signed latest.json successfully. Payload: ${payload}`);
