// Entry bundled by test/e2eCache.test.ts and test/readEncrypted.test.ts: the plaintext cache
// and the desktop vault from one bundle, so a test can run the cache on the vault-backed store.
export { cachePlaintext, getCachedPlaintext, readEncrypted, sweepPlaintextCache } from "../../src/lib/e2eCache";
export { packEncryptedMessagePlaintext, unpackEncryptedMessagePlaintext, withAttachmentsOf } from "../../src/lib/encryptedPayload";
export { initVaultBackend } from "../../src/lib/tauriVault";
