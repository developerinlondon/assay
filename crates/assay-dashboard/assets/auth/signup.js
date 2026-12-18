/* Sign-up controller: redeem invite, create passkey, show the new account. */
(function () {
  'use strict';

  const form = document.getElementById('signup-form');
  const done = document.getElementById('signup-done');
  const errorBox = document.getElementById('signup-error');
  const submit = document.getElementById('signup-submit');
  if (!form) return;

  function safeReturnTo(raw) {
    if (!raw) return null;
    try {
      const target = new URL(raw, window.location.origin);
      if (target.origin !== window.location.origin) return null;
      if (target.pathname.startsWith('//')) return null;
      return target.href;
    } catch (_error) {
      return null;
    }
  }
  const returnTo = safeReturnTo(form.dataset.returnTo);

  function postJson(url, body) {
    return fetch(url, {
      method: 'POST',
      credentials: 'same-origin',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    });
  }

  form.addEventListener('submit', function (event) {
    event.preventDefault();
    errorBox.textContent = '';
    submit.disabled = true;
    const idleLabel = submit.textContent;
    submit.textContent = 'Creating account…';

    const displayName = document.getElementById('display-name').value.trim();
    const email = document.getElementById('email').value.trim();
    const inviteCode = document.getElementById('invite-code').value.trim();

    postJson('/api/v1/engine/auth/signup/start', {
      invite_code: inviteCode,
      display_name: displayName,
      email: email || undefined,
    })
      .then(function (r) {
        if (!r.ok) throw new Error('invite-signup-failed');
        return r.json();
      })
      .then(function (session) {
        try { localStorage.setItem('assay-user-id', session.user_id); } catch (_e) { /* private mode */ }
        return postJson('/api/v1/engine/auth/passkey/register/start', {});
      })
      .then(function (r) {
        if (!r.ok) throw new Error('passkey-start-failed');
        return r.json();
      })
      .then(function (start) {
        return window.AssayWebAuthn.createCredential(start);
      })
      .then(function (finish) {
        return postJson('/api/v1/engine/auth/passkey/register/finish', finish);
      })
      .then(function (r) {
        if (!r.ok) throw new Error('passkey-finish-failed');
        return r.json();
      })
      .then(function () {
        if (returnTo) {
          window.location.assign(returnTo);
          return;
        }
        document.getElementById('signup-user-id').textContent =
          localStorage.getItem('assay-user-id') || '';
        form.hidden = true;
        done.hidden = false;
      })
      .catch(function (err) {
        const messages = {
          'invite-signup-failed': 'That invite code is invalid, expired, or already used.',
          'passkey-start-failed': 'Passkeys are not available on this deployment.',
          'passkey-finish-failed': 'Passkey creation failed. Ask your operator for a fresh invite.',
        };
        errorBox.textContent = messages[err.message] || 'Sign-up failed. Please try again.';
        submit.textContent = idleLabel;
        submit.disabled = false;
      });
  });
})();
