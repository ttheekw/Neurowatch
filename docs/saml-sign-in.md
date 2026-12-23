# Single sign-on (SAML 2.0)

People can sign in to NeuroWatch with their organization's SAML 2.0 identity
provider (IdP), such as Microsoft Entra ID, Okta, Keycloak, AD FS or
Shibboleth, in their web browser, instead of with a local account made on the
recorder. Their groups at the IdP decide what they may do. SAML sign-in is off
by default, and with it off nothing about sign-in changes.

SAML sign-in works in the desktop app. The NeuroWatch Cloud web portal keeps
its own sign-in and cannot read or change these settings. It can be used
beside [single sign-on with OpenID Connect](oidc-sign-in.md),
[directory sign-in (LDAP and Active Directory)](directory-sign-in.md) and
local accounts. If your IdP also offers OpenID Connect, prefer that: it needs
no certificates to look after.

## How it works

1. On the sign-in card, the user clicks **Sign in with** and the IdP's name.
2. The recorder opens its assertion consumer service (ACS), a listener at
   `http://127.0.0.1:<port>/saml/acs`, and makes a one-time `AuthnRequest`
   with a random ID and a random `RelayState`. The app opens the IdP's sign-in
   address in the system browser with the request (the HTTP-Redirect binding).
3. The user signs in at the IdP as they always do (with its own MFA, passkeys
   or company device checks). The IdP's page posts its signed answer, a SAML
   `Response`, back to the ACS through the browser (the HTTP-POST binding).
4. The recorder takes the post only with this sign-in's `RelayState`, checks
   the response (see [What is checked](#what-is-checked)), and maps the user's
   groups to a role. The browser page says how it went, and the app is signed
   in, or asks for a two-step code.

The password never passes through NeuroWatch. The sign-in waits 10 minutes at
most; **Cancel** on the card (or closing it, or choosing another way to sign
in) stops it at once. Only SP-initiated sign-in is supported: an answer the
IdP sends without NeuroWatch asking (IdP-initiated sign-in, for example from
a "My Apps" portal) is refused.

**The browser must run on the recorder's computer.** The ACS is on
`127.0.0.1`, which is the recorder's own computer, as for
[OpenID Connect](oidc-sign-in.md). When the app connects to a recorder on
another computer over the network, SAML sign-in only works if the browser can
reach that recorder's `127.0.0.1`, which it normally cannot; sign in with a
local or directory account there.

## Before you start

- Turn on **Require sign-in on this recorder** in **≡ → Users & Permissions…**,
  with at least one **local admin** account. SAML sign-in needs one at all
  times, so an admin can always sign in (break-glass), also when the IdP
  cannot be reached or its certificate has expired. The recorder refuses to
  remove or demote the last local admin while SAML sign-in is on, and an admin
  from the IdP does not count. **Use a local account** stays on the sign-in
  card.
- Choose a **fixed ACS port** (for example `8485`). Most IdPs need the exact
  ACS address registered, port included. With **Any free port**, the port
  changes at every sign-in and only IdPs that accept any port for `127.0.0.1`
  work.
- Register NeuroWatch with the IdP as a SAML 2.0 application (service
  provider, SP):

  | At the IdP | Value |
  | --- | --- |
  | Entity ID (Identifier, Audience URI) | `urn:neurowatch:recorder`, or the **SP entity ID** you set |
  | ACS address (Reply URL, Single sign-on URL), HTTP-POST | `http://127.0.0.1:8485/saml/acs`, with your port |
  | Signing | Sign the assertion, the response, or both, with SHA-256 |
  | Assertion encryption | Off (NeuroWatch does not read encrypted assertions) |
  | Signed requests | Not required (NeuroWatch's requests are not signed) |
  | NameID | A stable, unique ID per person, for example persistent |

  **Copy SP Metadata XML** gives the same in the SAML metadata format, for IdPs
  that import it.
- Some IdPs accept an `http://` ACS address only for loopback addresses, or
  warn about it. NeuroWatch's ACS address is always plain HTTP on
  `127.0.0.1`: the answer never leaves this computer, and it is signed.
- Note the IdP's **metadata URL**, or download its metadata XML. It holds the
  IdP's entity ID, its sign-in address and its signing certificates.

### Microsoft Entra ID

- **Enterprise applications → New application → Create your own
  application** (a non-gallery application), then **Single sign-on → SAML**.
- **Basic SAML Configuration:** **Identifier (Entity ID)** is the SP entity
  ID; **Reply URL (Assertion Consumer Service URL)** is the ACS address.
- **Attributes & Claims → Add a group claim:** **Security groups** (or
  **Groups assigned to the application**). Entra ID sends them as
  `http://schemas.microsoft.com/ws/2008/06/identity/claims/groups`, with the
  groups' **object IDs**: set **Groups** in NeuroWatch to that URI (the
  **Entra ID** button beside it does so) and map the object IDs. A user in more
  than 150 groups gets no groups in the assertion; assign the app to fewer
  groups in that case.
- **User name:** Entra ID's NameID is the user principal name by default. For
  a NameID that never changes, choose **Persistent** or the object ID, and set
  **User name** to
  `http://schemas.xmlsoap.org/ws/2005/05/identity/claims/name` so people keep
  readable names in NeuroWatch.
- **Email and display name:** set them to
  `http://schemas.xmlsoap.org/ws/2005/05/identity/claims/emailaddress` and
  `http://schemas.microsoft.com/identity/claims/displayname`.
- **Metadata:** import the **App Federation Metadata Url** from **SAML
  Certificates**.
- **MFA:** when the user passed MFA, Entra ID lists
  `http://schemas.microsoft.com/claims/multipleauthn` in its
  `http://schemas.microsoft.com/claims/authnmethodsreferences` attribute,
  which NeuroWatch reads (see [Two-step sign-in](#two-step-sign-in-and-the-idps-mfa)).

### Okta

- **Applications → Create App Integration → SAML 2.0.**
- **Single sign-on URL** is the ACS address (with **Use this for Recipient
  URL and Destination URL**); **Audience URI (SP Entity ID)** is the SP entity
  ID; **Name ID format** Persistent or EmailAddress.
- **Group Attribute Statements:** name `groups`, with a filter such as
  **Matches regex** `.*` (or only the groups you map).
- **Metadata:** import the **Metadata URL** from the **Sign On** tab.

### Keycloak

- **Clients → Create client**, client type **SAML**, with the SP entity ID as
  the **Client ID**. Add the ACS address to **Valid redirect URIs** and set it
  as the **Assertion Consumer Service POST Binding URL** (under **Advanced**).
- **Keys:** turn **Client signature required** off (NeuroWatch does not sign
  its requests), and **Encrypt assertions** off.
- **Signature and Encryption:** **Sign assertions** on; algorithm
  `RSA_SHA256`.
- **Groups:** add a **Group list** mapper to the client's dedicated scope,
  with the attribute name `groups`, **Single Group Attribute** on and **Full
  group path** off.
- **Metadata:** import
  `https://keycloak.example.com/realms/<realm>/protocol/saml/descriptor`.

## Setting it up

Open **≡ → Users & Permissions…** and the **SAML 2.0** page:

| Setting | What it is |
| --- | --- |
| **Allow sign-in with SAML 2.0** | On or off. |
| **Name at sign-in** | The IdP's name on the sign-in card ("Sign in with Example"). |
| **SP entity ID** | This recorder's name at the IdP, and the audience its assertions must name; default `urn:neurowatch:recorder`. **Copy** puts it on the clipboard. |
| **ACS port** | The ACS listener's port on `127.0.0.1`, from 1024 to 65535, or **Any free port**. |
| **ACS address** | The address to register with the IdP (read only); **Copy** puts it on the clipboard. |
| **Copy SP Metadata XML** | This recorder's SP metadata (entity ID and ACS address, HTTP-POST), for the IdP's admin. |
| **IdP metadata URL** and **Import** | Reads the IdP's metadata from its `https://` address and fills in the IdP's fields below. Nothing is saved until you save. |
| **IdP metadata XML** and **Import Pasted XML** | The same, from metadata pasted in. |
| **IdP entity ID** | The IdP's entity ID: the issuer every response and assertion must name. |
| **SSO URL** | The IdP's sign-in address for the HTTP-Redirect binding (`https://…`). |
| **Signing certificates** | The IdP's signing certificates (PEM, or bare base64 as in metadata). A signature by any of them is accepted, so during a certificate rotation enter both. Their names, key types, end dates and SHA-256 fingerprints are shown below them. |
| **CA certificate / Fingerprint** | For a metadata URL whose certificate is not signed by a CA this computer trusts (as for [OpenID Connect](oidc-sign-in.md#certificates)). |
| **User name** | The attribute naming the user; empty: the NameID. |
| **Groups** | The attribute with the user's groups; default `groups`. |
| **Email / Display name** | The attributes with the user's email address and full name; default `email` and `displayName`. |
| **Groups and roles** | See [Groups and roles](#groups-and-roles). |
| **Trust provider MFA** | See [Two-step sign-in](#two-step-sign-in-and-the-idps-mfa). On by default. |
| **Longest session** | How long a SAML session lasts at most; default 12 hours, from 5 minutes to 7 days. See [Sessions](#sessions). |

Attribute names are compared whole, then without regard to case, and an
attribute's `FriendlyName` works as well as its `Name`.

**Test Settings** checks the settings on the page (nothing is saved and
nobody signs in): whether everything sign-in needs is there, the
certificates' dates (an expired certificate, or one that expires within 30
days, is warned about), whether the fixed ACS port is free, and, with a
metadata URL, whether the metadata can be read and still matches the entity
ID, the sign-in address and the certificates entered (new certificates there
usually mean the IdP is rotating its certificate: import the metadata again).
**Save SAML Settings** saves them; the recorder checks them first.

Turning SAML sign-in off, or changing the IdP entity ID, signs out every SAML
user at once.

## What is checked

Every answer is refused unless all of these hold:

- **Read safely.** The XML has no document type declaration or entities (no
  XXE), is at most 1 MiB, 50,000 nodes and 64 levels deep, and no `ID` is given
  twice anywhere in it.
- **Shape.** The root is a SAML 2.0 `samlp:Response` holding exactly one
  `saml:Assertion` in the whole document, as its direct child. An
  `EncryptedAssertion` is refused. A signature may only be a direct child of
  the response or of that assertion.
- **Status** is `Success`; otherwise the IdP's refusal is shown and logged.
- **Signatures** (XML Signature, enveloped, with exclusive XML
  canonicalization with or without comments, `InclusiveNamespaces` allowed)
  are checked against the configured certificates only; a certificate in the
  response itself is ignored. Each signature must have exactly one reference,
  `#<ID>` of the element holding it, and only the enveloped and exclusive
  canonicalization transforms. The assertion's signature, the response's, or
  both are accepted; every signature present must verify, and at least one
  must cover the assertion. Accepted: RSA with SHA-256, SHA-384 or SHA-512
  (keys of 2048 bits or more), ECDSA P-256 with SHA-256 and P-384 with
  SHA-384; digests SHA-256, SHA-384 and SHA-512. SHA-1 is refused.
- **The response:** `InResponseTo` is this sign-in's request ID;
  `Destination`, when given, is this sign-in's ACS address; `Issuer`, when
  given, is the IdP entity ID.
- **The assertion, and only the verified one:** its `Issuer` is the IdP
  entity ID; it has a `NameID`; a bearer `SubjectConfirmation` names this ACS
  address as `Recipient` and this request as `InResponseTo`, with a
  `NotOnOrAfter` still ahead; its `Conditions` hold now (`NotBefore`,
  `NotOnOrAfter`), and every `AudienceRestriction` names the SP entity ID; it
  has an `AuthnStatement`, whose `SessionNotOnOrAfter` (if any) is ahead.
- **Times** allow 60 seconds of difference between the clocks of this
  computer and the IdP, either way.
- **Once only.** An assertion's ID is remembered until it expires, and the
  same assertion is refused a second time (a replay).

Text is read whole: a comment inside the `NameID` or an attribute value (which
a signature does not cover) cannot cut it short.

## Groups and roles

Each row of **Groups and roles** maps a group to a role (Viewer, Operator or
Admin) and, for Viewers and Operators, to cameras, as for
[OpenID Connect](oidc-sign-in.md#groups-and-roles). Of a user's groups listed
here, the **highest role wins**, and the cameras of every row with that role
add up (Admins see every camera). A user in **no listed group cannot sign
in**: the sign-in is refused, says so in the browser and on the card, and is
in the audit log.

Users are made at their first sign-in, as `saml:<name>` (the **User name**
attribute, or else the NameID), and kept apart from local, directory and
OpenID Connect accounts of the same name. Each is bound to the IdP entity ID
and their **NameID**, which identifies them: someone else at the same IdP can
never take over the name, and a renamed person keeps their account. Their role
and cameras are read again at every sign-in. They appear in **Users &
Permissions** with "SAML single sign-on"; their role is changed at the IdP,
and **Remove** signs them out (they can sign in again while their groups allow
it).

SAML users change their password at the IdP, not in NeuroWatch.

## Two-step sign-in and the IdP's MFA

**Trust provider MFA** is on by default. NeuroWatch then asks no two-step code
of its own when the assertion shows the user passed the IdP's own MFA, that is
when its `AuthnContextClassRef`, or a value of Microsoft's
`http://schemas.microsoft.com/claims/authnmethodsreferences` attribute, is
exactly one of:

- `urn:oasis:names:tc:SAML:2.0:ac:classes:TimeSyncToken`
- `urn:oasis:names:tc:SAML:2.0:ac:classes:MobileTwoFactorContract`
- `urn:oasis:names:tc:SAML:2.0:ac:classes:MobileTwoFactorUnregistered`
- `urn:oasis:names:tc:SAML:2.0:ac:classes:SmartcardPKI`
- `urn:oasis:names:tc:SAML:2.0:ac:classes:SoftwarePKI`
- `https://refeds.org/profile/mfa`
- `http://schemas.microsoft.com/claims/multipleauthn`

Otherwise (the setting off, or a sign-in with another context such as
`PasswordProtectedTransport`), users who turned on NeuroWatch's two-step
sign-in give a code after the browser, as local users do after their password.

A SAML user has no password in NeuroWatch: turning two-step sign-in on or off
in **≡ → Two-Step Sign-In…** needs a sign-in less than 10 minutes old instead
(sign out and in again if it is older). An admin resets it as for any user.

## Sessions

A SAML session ends at the IdP's `SessionNotOnOrAfter`, or after **Longest
session**, whichever comes first. SAML has no way for the recorder to ask the
IdP later whether the user may still sign in, so the longest session is how
soon a user turned off at the IdP loses access here; shorten it if that
matters. Sessions also end when the user is removed, when SAML sign-in is
turned off, and when the IdP entity ID changes. Signing out of NeuroWatch does
not sign the user out of the IdP (single logout is not supported).

## Audit log

**≡ → Audit Log** shows **Sign-in** and **Sign-in failed** entries with the
method `saml` and, for failures, the reason (`no_mapped_group`,
`invalid_signature`, `invalid_response`, `invalid_assertion`,
`assertion_time`, `assertion_replayed`, `idp_refused`, `saml_settings`,
`name_taken`, `sso_off`…), whether the IdP's MFA was shown and its
`AuthnContextClassRef`; **SAML settings changed** with each changed setting
before and after (certificates by their SHA-256 fingerprint); and **SAML
session ended** with its reason (`session_not_on_or_after`, `max_session` or
`settings_changed`). The assertion itself is never logged or stored.

When NeuroWatch asks a two-step code after the browser, the sign-in is
recorded when the code is checked: **Sign-in** with `"second_step": true`, or
**Sign-in failed** with the reason (`wrong_code`, `challenge_invalid`,
`locked_out`…). A sign-in left without its code leaves no **Sign-in** entry.

## Troubleshooting

- **The IdP shows an error about the reply or ACS address:** register exactly
  the **ACS address** shown (with `127.0.0.1`, not `localhost`, and its port),
  and set a fixed ACS port.
- **"Port … is used by another program":** choose another fixed ACS port, and
  register its new ACS address with the IdP.
- **"The sign-in could not be verified":** the audit log says why. With
  `invalid_signature`, the IdP signs with a certificate not entered here (it
  may have rotated it: import its metadata again), or with SHA-1 (set it to
  SHA-256). With `invalid_assertion`, check the IdP entity ID, the SP entity
  ID (the audience) and the ACS address. With `invalid_response`, check that
  assertion encryption is off.
- **"…the times in the IdP's answer do not hold":** check this computer's
  clock (within 60 seconds of the IdP's).
- **"…is not allowed to use this recorder":** the user is in no listed group.
  Check the **Groups** attribute name (Entra ID sends object IDs under a URI)
  and that the IdP sends groups at all.
- **The IdP refused the request because it is not signed:** turn off signed
  requests for this application at the IdP.
