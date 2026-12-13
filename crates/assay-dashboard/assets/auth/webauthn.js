/* WebAuthn ceremony helpers for the sign-up and login pages. Converts
 * engine ceremony JSON (base64url byte fields) to/from the browser's
 * navigator.credentials shapes. Window.AssayWebAuthn exposes
 * createCredential/getCredential(startJson) -> { nonce, response }. */
(function () {
  'use strict';

  function b64urlDecode(input) {
    if (input instanceof Uint8Array) return input;
    if (Array.isArray(input)) return Uint8Array.from(input);
    const padded = String(input).replace(/-/g, '+').replace(/_/g, '/');
    const withPad = padded + '='.repeat((4 - (padded.length % 4)) % 4);
    const binary = atob(withPad);
    const bytes = new Uint8Array(binary.length);
    for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
    return bytes;
  }

  function b64urlEncode(buffer) {
    const bytes = new Uint8Array(buffer);
    let binary = '';
    for (let i = 0; i < bytes.length; i++) binary += String.fromCharCode(bytes[i]);
    return btoa(binary).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
  }

  function publicKeyOf(startJson) {
    const ch = (startJson && (startJson.challenge || startJson.publicKey || startJson.public_key)) || {};
    return ch.publicKey || ch.public_key || ch;
  }

  function toCreationOptions(startJson) {
    const pk = publicKeyOf(startJson);
    const user = pk.user || {};
    return {
      rp: { id: pk.rp && pk.rp.id, name: pk.rp && pk.rp.name },
      user: {
        id: b64urlDecode(user.id),
        name: user.name,
        displayName: user.displayName || user.display_name || user.name,
      },
      challenge: b64urlDecode(pk.challenge),
      pubKeyCredParams: (pk.pubKeyCredParams || pk.pub_key_cred_params || []).map(function (p) {
        return { type: p.type, alg: p.alg };
      }),
      timeout: pk.timeout,
      excludeCredentials: (pk.excludeCredentials || pk.exclude_credentials || []).map(function (c) {
        return {
          type: c.type || 'public-key',
          id: b64urlDecode(c.id),
          transports: c.transports,
        };
      }),
      authenticatorSelection: pk.authenticatorSelection || pk.authenticator_selection,
      attestation: pk.attestation || 'none',
    };
  }

  function toRequestOptions(startJson) {
    const pk = publicKeyOf(startJson);
    return {
      challenge: b64urlDecode(pk.challenge),
      timeout: pk.timeout,
      rpId: pk.rpId || pk.rp_id || (pk.rp && pk.rp.id),
      allowCredentials: (pk.allowCredentials || pk.allow_credentials || []).map(function (c) {
        return {
          type: c.type || 'public-key',
          id: b64urlDecode(c.id),
          transports: c.transports,
        };
      }),
      userVerification: pk.userVerification || pk.user_verification || 'preferred',
    };
  }

  function serializeCredential(startJson, cred, response) {
    return {
      nonce: startJson.nonce,
      response: {
        id: cred.id,
        rawId: b64urlEncode(cred.rawId),
        type: cred.type,
        response: response,
        clientExtensionResults: {},
      },
    };
  }

  async function createCredential(startJson) {
    const cred = await navigator.credentials.create({ publicKey: toCreationOptions(startJson) });
    if (!cred) throw new Error('passkey creation was cancelled');
    return serializeCredential(startJson, cred, {
      attestationObject: b64urlEncode(cred.response.attestationObject),
      clientDataJSON: b64urlEncode(cred.response.clientDataJSON),
      transports: cred.response.getTransports ? cred.response.getTransports() : undefined,
    });
  }

  async function getCredential(startJson) {
    const cred = await navigator.credentials.get({ publicKey: toRequestOptions(startJson) });
    if (!cred) throw new Error('passkey sign-in was cancelled');
    return serializeCredential(startJson, cred, {
      authenticatorData: b64urlEncode(cred.response.authenticatorData),
      clientDataJSON: b64urlEncode(cred.response.clientDataJSON),
      signature: b64urlEncode(cred.response.signature),
      userHandle: cred.response.userHandle ? b64urlEncode(cred.response.userHandle) : null,
    });
  }

  window.AssayWebAuthn = { createCredential: createCredential, getCredential: getCredential };
})();
