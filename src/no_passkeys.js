// Runs at document start in every frame of a build without Apple's browser passkey entitlement
// (web.rs, `passkeys_allowed`). WebKit can't reach passkeys there for sites other than the app's
// own, but a site can't tell: it offers "Use your passkey" and then fails. Saying there is no
// passkey authenticator here makes sites offer their password path. navigator.credentials itself
// is left alone, so a site that asks for a security key still gets whatever WebKit can do.
(() => {
  const P = window.PublicKeyCredential;
  if (!P) return;
  const set = (name, fn) => {
    try {
      Object.defineProperty(P, name, { value: fn, configurable: true, writable: true });
    } catch (_) {}
  };
  set('isUserVerifyingPlatformAuthenticatorAvailable', function isUserVerifyingPlatformAuthenticatorAvailable() {
    return Promise.resolve(false);
  });
  // Passkeys offered in a field's autofill menu.
  set('isConditionalMediationAvailable', function isConditionalMediationAvailable() {
    return Promise.resolve(false);
  });
  const caps = P.getClientCapabilities;
  if (typeof caps === 'function') {
    set('getClientCapabilities', function getClientCapabilities() {
      return caps.call(P).then((c) =>
        Object.assign({}, c, {
          conditionalCreate: false,
          conditionalGet: false,
          hybridTransport: false,
          passkeyPlatformAuthenticator: false,
          userVerifyingPlatformAuthenticator: false,
        }),
      );
    });
  }
})();
