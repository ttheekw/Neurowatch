# Single sign-on (OpenID Connect)

People can sign in to NeuroWatch with their organization's sign-in provider,
such as Microsoft Entra ID, Okta, Keycloak or Google, in their web browser,
instead of with a local account made on the recorder. Their groups at the
provider decide what they may do. Single sign-on is off by default, and with
it off nothing about sign-in changes.

Single sign-on works in the desktop app (on this computer, or connecting to a
recorder over the network). The NeuroWatch Cloud web portal keeps its own
sign-in and cannot read or change these settings. It can be used beside
[directory sign-in (LDAP and Active Directory)](directory-sign-in.md) and local
accounts. For an identity provider that offers SAML 2.0 only, see
[Single sign-on (SAML 2.0)](saml-sign-in.md).

## How it works

1. On the sign-in card, the user clicks **Sign in with** and the provider's
   name.
2. The recorder starts a sign-in: it opens a listener on `127.0.0.1` on a free
   port, and makes a one-time `state`, `nonce` and PKCE code verifier. The app
   opens the provider's sign-in page in the system browser.
3. The user signs in at the provider as they always do (with its own MFA,
   passkeys or company device checks). The provider sends the browser back to
   `http://127.0.0.1:<port>/callback` with a one-time code.
4. The recorder checks the `state`, exchanges the code (with the PKCE
   verifier, and the client secret if there is one) for tokens, and checks the
   ID token: its signature against the provider's published keys (JWKS), its
   issuer, audience, nonce and times (`exp`, `iat`, `nbf`).
5. The user's groups are mapped to a role. The browser page says how it went,
   and the app is signed in, or asks for a two-step code.

This is the OAuth 2.0 authorization code flow with PKCE (`S256`) for native
apps (RFC 8252): the password never passes through NeuroWatch, and a code
caught on the way is useless without the verifier only the recorder has. The
sign-in waits 10 minutes at most; **Cancel** on the card (or closing it, or
choosing another way to sign in) stops it at once.

## Before you start

- Turn on **Require sign-in on this recorder** in **≡ → Users & Permissions…**,
  with at least one **local admin** account. Single sign-on needs one at all
  times, so an admin can always sign in (break-glass), also when the provider
  cannot be reached. The recorder refuses to remove or demote the last local
  admin while single sign-on is on, and an admin from the provider does not
  count. **Use a local account** stays on the sign-in card.
- Register NeuroWatch with your provider as a **native, desktop or public**
  application using the authorization code flow, with this redirect address:

  ```
  http://127.0.0.1/callback
  ```

  NeuroWatch adds a free port when it signs in (for example
  `http://127.0.0.1:53817/callback`). RFC 8252 asks providers to accept any
  port for a `127.0.0.1` address; see your provider below.
- Note the provider's **issuer** address and the application's **client ID**
  (and its **client secret** if the provider gives one).
- The issuer must be an `https://` address. NeuroWatch reads
  `<issuer>/.well-known/openid-configuration` and the provider's keys from
  there, and talks to the provider over HTTPS only.

### Microsoft Entra ID

- **App registrations → New registration.** Under **Redirect URI** choose
  **Public client/native (mobile & desktop)** and enter
  `http://127.0.0.1/callback`. Entra ID ignores the port of a loopback
  address. No client secret is needed.
- **Issuer:** `https://login.microsoftonline.com/<tenant ID>/v2.0`.
- **Groups:** **Token configuration → Add groups claim**, with **Security
  groups**. The ID token then has a `groups` claim with the groups' **object
  IDs**: map those IDs (copy them from **Groups** in the Entra admin center).
  A user in more than 200 groups gets no `groups` claim; assign the app to
  fewer groups (**Groups assigned to the application**) in that case.
- **Scopes:** `openid profile email offline_access` (Entra ID has no `groups`
  scope; it may warn about it, so remove it).

### Okta

- **Applications → Create App Integration → OIDC → Native Application**, with
  the **Authorization Code** and **Refresh Token** grant types and
  `http://127.0.0.1/callback` as a sign-in redirect URI.
- **Issuer:** your authorization server, for example
  `https://example.okta.com/oauth2/default`.
- **Groups:** add a `groups` claim to the ID token on the authorization server
  (**Security → API → Authorization Servers → Claims**, a filter such as
  **Matches regex** `.*`), or use the `groups` scope.
- Try a sign-in after setting it up. If Okta refuses it with a `redirect_uri`
  error because the port differs, see [Troubleshooting](#troubleshooting).

### Keycloak

- **Clients → Create client**, OpenID Connect, **Client authentication off**
  (a public client), **Standard flow** on. Add `http://127.0.0.1/callback` to
  **Valid redirect URIs**: Keycloak accepts a loopback address on any port.
  Set **Proof Key for Code Exchange Code Challenge Method** to `S256` in the
  client's advanced settings.
- **Issuer:** `https://keycloak.example.com/realms/<realm>`.
- **Groups:** add a **Group Membership** mapper to the client's dedicated
  scope, with the token claim name `groups` and **Full group path** off (or
  map the full paths, such as `/Guards`). Realm roles work too: set the groups
  claim to `realm_access.roles`.

### Google

- **Google Cloud console → Credentials → Create OAuth client ID →
  Desktop app.** Google accepts a loopback address on any port for desktop
  clients. It gives a client secret, which a desktop client must send: enter
  it.
- **Issuer:** `https://accounts.google.com`.
- **Groups:** Google's ID token has no groups. Set the groups claim to `hd`
  (the user's Google Workspace domain) and map your domain, for example
  `example.com` to Viewer; or set it to `email` and map each person's address.
- **Scopes:** `openid profile email` (Google gives a refresh token only with
  `access_type=offline`, which NeuroWatch does not ask for; see
  [Re-checks](#re-checks-when-the-provider-changes)).

## Setting it up

Open **≡ → Users & Permissions…** and the **Single sign-on (OIDC)** page:

| Setting | What it is |
| --- | --- |
| **Allow sign-in with single sign-on** | On or off. |
| **Name at sign-in** | The provider's name on the sign-in card ("Sign in with Example"). |
| **Issuer** | The provider's issuer address (`https://…`). |
| **Client ID** | The application's client ID at the provider. |
| **Client secret** | Only for a confidential client. Stored encrypted, never shown again; leave it empty to keep the stored one. **Remove the stored secret** makes it a public client (PKCE still protects the sign-in). |
| **Scopes** | Asked of the provider; default `openid profile email groups`. Add `offline_access` for a refresh token. |
| **Groups claim** | The ID token claim with the user's groups; default `groups`. A dotted path reaches into objects (`realm_access.roles`). A list, or text separated by commas or spaces. |
| **Read groups from UserInfo** | When the ID token has no groups claim, ask the provider's UserInfo endpoint (on by default). |
| **CA certificate / Fingerprint** | For a provider whose certificate is not signed by a CA this computer trusts (see [Certificates](#certificates)). |
| **Redirect address** | `http://127.0.0.1/callback`, to register with the provider (read only). |
| **Trust the provider's MFA** | See [Two-step sign-in](#two-step-sign-in-and-the-providers-mfa). On by default. |
| **Check users again every** | How often signed-in users are checked with the provider; default 15 minutes. |

**Test Connection** reads the provider's discovery document and keys with the
settings on the page (nothing is saved, no secret is sent and nobody signs
in), and shows the issuer, the signing keys, whether there is a UserInfo
endpoint and any warnings, for example a scope the provider does not list or
a missing `offline_access`. **Save Single Sign-On Settings** saves them; the
recorder checks them first.

Changing the issuer or the client ID needs the client secret again (it is
never sent to another provider or client). Turning single sign-on off, or
pointing it at another provider, signs out every single sign-on user at once.

### Certificates

By default the provider's certificate must be signed by a certificate
authority this computer trusts, and name the issuer's host. For a private CA,
choose its certificate file (PEM); for a self-signed provider, enter its
certificate's SHA-256 fingerprint (the certificate is then pinned and nothing
else is accepted). Choose one, not both.

## Groups and roles

Each row of **Groups and roles** maps a group to a role (Viewer, Operator or
Admin) and, for Viewers and Operators, to cameras. Group names are compared
whole and without regard to case. Of a user's groups listed here, the
**highest role wins**, and the cameras of every row with that role add up
(Admins see every camera). A user in **no listed group cannot sign in**: the
sign-in is refused, says so in the browser and on the card, and is in the
audit log.

Users are made at their first sign-in, as `oidc:<name>` (the
`preferred_username` claim, or else the email address or the subject), and
kept apart from local and directory accounts of the same name. Each is bound
to the provider's issuer and subject (`sub`): someone else at the same
provider can never take over the name, and a renamed person keeps their
account. Their role and cameras are read again at every sign-in. They appear
in **Users & Permissions** with "single sign-on"; their role is changed at the
provider, and **Remove** signs them out (they can sign in again while their
groups allow it).

Single sign-on users change their password at the provider, not in
NeuroWatch.

## Two-step sign-in and the provider's MFA

**Trust the provider's MFA** is on by default. When the ID token's `amr`
claim shows the user passed the provider's own MFA (`mfa`, `otp`, `hwk`,
`swk`, `fido`, `sms`, `totp` or `webauthn`), NeuroWatch asks no two-step code
of its own. Otherwise (the setting off, or a sign-in without those values,
or a provider that sends no `amr`), users who turned on NeuroWatch's
two-step sign-in give a code after the browser, as local users do after their
password.

A single sign-on user has no password in NeuroWatch: turning two-step sign-in
on or off in **≡ → Two-Step Sign-In…** needs a sign-in less than 10 minutes
old instead (sign out and in again if it is older). An admin resets it as for
any user.

## Re-checks: when the provider changes

Every 15 minutes (or as set) each signed-in single sign-on user is checked
with the provider, with tokens kept in the recorder's memory only (never on
disk, in logs or in the audit log):

- With a **refresh token** (ask for `offline_access`): the tokens are
  refreshed, and the groups are read again from the new ID token or UserInfo.
- Without one: UserInfo is asked with the access token while it is valid.

Then:

- **Refused** by the provider (`invalid_grant`, or UserInfo refusing a token
  that has not expired: the user was turned off, deleted or signed out
  everywhere), or **no longer in a listed group**: their sessions end at once.
- **Role or cameras changed:** their open sessions get the new role at their
  next request.
- **The provider cannot be asked** (unreachable, a certificate problem, a
  server error, or the access token expired without a refresh token): sessions
  are kept and tried again at the next interval. Once three intervals pass
  without the provider confirming the user, their sessions end. Local
  accounts are never affected.

## Audit log

**≡ → Audit Log** shows **Sign-in** and **Sign-in failed** entries with the
method `oidc` and, for failures, the reason (`no_mapped_group`,
`invalid_id_token`, `provider_refused`, `provider_unreachable`,
`provider_tls`, `client_refused`, `token_revoked`, `name_taken`…), and
whether the provider's MFA was used; **Single sign-on settings changed**
(which settings changed, never their values or the client secret); **User
changed** when a re-check changes someone's role; and **Single sign-on
session ended** with its reason.

When NeuroWatch asks a two-step code after the browser, the sign-in is
recorded when the code is checked: **Sign-in** with `"second_step": true`, or
**Sign-in failed** with the reason (`wrong_code`, `challenge_invalid`,
`locked_out`…). A sign-in left without its code leaves no **Sign-in** entry.

## Troubleshooting

- **The browser shows a `redirect_uri` error at the provider:** register
  exactly `http://127.0.0.1/callback` (not `localhost`). If the provider
  compares the port too, it does not follow RFC 8252 for native apps; check
  its settings for loopback or native redirect addresses.
- **"Single sign-on is not available right now":** **Test Connection** shows
  why: the issuer address, the network, or the certificate (see
  [Certificates](#certificates)).
- **"The sign-in could not be verified":** the ID token failed a check.
  Check the computer's clock (within 2 minutes), the client ID, and that the
  issuer is exactly the provider's (with or without the trailing `/`).
- **"…is not allowed to use this recorder":** the user is in no listed
  group. Check the groups claim (Entra ID sends object IDs), and that the
  provider puts groups in the ID token or UserInfo.
- **The provider refused the client:** the client secret is wrong or missing
  for a confidential client; enter it again, or make the client public.
- **Signed-in users are signed out some time after signing in:** without a
  refresh token the provider can confirm them only while their access token
  lasts (often an hour); about three re-check intervals later their sessions
  end. Add the `offline_access` scope.
