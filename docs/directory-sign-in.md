# Directory sign-in (LDAP and Active Directory)

People can sign in to NeuroWatch with their organization's LDAP or Active
Directory account instead of a local account made on the recorder. Their
directory groups decide what they may do. Directory sign-in is off by default,
and with it off nothing about sign-in changes.

Directory sign-in works in the desktop app (on this computer, or connecting to
a recorder over the network). The NeuroWatch Cloud web portal keeps its own
sign-in and cannot read or change these settings.

To sign in through your organization's identity provider in the browser
instead (Microsoft Entra ID, Okta, Keycloak, Google), see
[Single sign-on (OpenID Connect)](oidc-sign-in.md) or
[Single sign-on (SAML 2.0)](saml-sign-in.md). They can all be on together.

## Before you start

- Turn on **Require sign-in on this recorder** in **≡ → Users & Permissions…**,
  with at least one **local admin** account. Directory sign-in needs one at all
  times, so an admin can always sign in, also when the directory cannot be
  reached. The recorder refuses to remove or demote the last local admin while
  directory sign-in is on.
- A **service account** in the directory that may read users and their groups
  (a normal user account is enough on Active Directory). NeuroWatch signs in
  with it to look people up.
- The directory server's address. NeuroWatch only talks to it over an
  encrypted connection unless you choose otherwise:
  - `ldaps://dc.example.com` (port 636): TLS from the start.
  - `ldap://dc.example.com` (port 389) with **Use StartTLS**: the connection
    is switched to TLS before anything else is sent.
  - `ldap://` without StartTLS sends passwords readable across the network.
    It is refused unless you tick **Allow unencrypted LDAP (not recommended)**;
    use it only for testing on a network you trust.

## Setting it up

Open **≡ → Users & Permissions…** and the **Directory (LDAP / Active
Directory)** page.

| Setting | What to enter |
| --- | --- |
| **Allow sign-in with directory accounts** | Turns directory sign-in on. |
| **Name at sign-in** | What the sign-in card calls the directory, for example *Head office*. |
| **Server** | `ldaps://…` or `ldap://…`, optionally with a port. |
| **CA certificate** | Optional. The certificate authority that signed the server's certificate, as a PEM file on the recorder's computer. Without it, the public certificate authorities are trusted. |
| **Fingerprint** | Optional, instead of a CA certificate. The SHA-256 fingerprint of the server's own certificate (for a self-signed one): only that exact certificate is accepted. With or without colons. |
| **Base DN** | Where users are looked for, for example `DC=example,DC=com`. |
| **Bind DN** and **Bind password** | The service account. |
| **User filter** | Which entries are people. The default suits Active Directory: `(&(objectCategory=person)(objectClass=user))`. |
| **Name attributes** | The attributes a typed name is compared with, most important first. Default `sAMAccountName, userPrincipalName`, so people can type `ann` or `ann@example.com`. The first one names the user on this recorder. |
| **Group attribute** | Where a user's groups are listed. Default `memberOf`. |
| **Include nested groups** | Active Directory only: also count the groups a user's groups are in. |
| **Groups and roles** | See below. |
| **Trust the directory's own MFA** | See [Two-step sign-in](#two-step-sign-in). Off by default. |
| **Check users again every** | How often signed-in directory users are looked up again. Default 15 minutes, from 1 minute to 24 hours. |

**Test Connection** connects with what the page shows (saved or not), signs
in as the service account and, if you typed a user name next to it, shows that
user's entry, groups and the role they would get. It starts no session and
saves nothing. **Save Directory Settings** saves the page; the recorder checks
it first.

### The service account's password

The bind password is stored encrypted in the configuration. Its key is a
separate file, `accounts/directory.key` next to `config.json` (on Linux,
readable only by the computer user that runs the recorder). The password is
never shown again, written to logs or the audit log, or sent back to the app:
the page only says it is stored, and keeps it unless you type a new one. If
you change the server's address, its port, how it is encrypted, or the bind
DN, type the password again, so it is never sent to another server or account
by mistake. If the key file is lost, type the password again.

## Groups and roles

Each row maps a directory group to a role (**Viewer**, **Operator** or
**Admin**) and, for viewers and operators, to cameras (none ticked: every
camera). Name a group by its full DN
(`CN=Guards,OU=Groups,DC=example,DC=com`) or by its name (`Guards`, compared
with the first part of the group's DN). Case does not matter.

- Of all the groups a user is in that the list names, the **highest role
  wins**.
- The rows with that role give the cameras: every camera if one of them ticks
  none, otherwise every camera any of them ticks. Admins always have every
  camera.
- Someone in **none** of the listed groups cannot sign in. They are told
  *wrong user name or password*, as for a wrong password.

People do not need an account on the recorder first. At their first sign-in
the recorder remembers them as `directory:<name>` (for example
`directory:ann`), and reads their role and cameras from their groups again at
every sign-in and every re-check. They appear in **Users & Permissions** marked
*from the directory*; their role comes from their groups, so they cannot be
edited there. **Remove** forgets one (and signs them out); they are remembered
again at their next sign-in. Directory names never match local accounts: a
directory user `ann` and a local user `ann` are two different people, and
neither can sign in as, or change, the other.

## Signing in

With directory sign-in on, the sign-in card asks for the directory account
(the name shown is the **Name at sign-in**), with **Use a local account**
beneath it to sign in with a local account instead, and back with **Use a
directory account**. Scripts and older apps that do not say which kind of
account they mean are signed in with a local account of that name if there is
one, otherwise with the directory.

- An empty password is refused before anything is sent to the directory
  (many servers accept an empty password as an anonymous sign-in).
- Accounts turned off in Active Directory cannot sign in.
- Wrong passwords, unknown names, turned-off accounts and people outside the
  listed groups all get the same answer, *wrong user name or password*, and
  count toward the same lockout as local sign-ins (after 5 tries, a growing
  wait). The audit log records the real reason.
- When the directory cannot be reached (or its certificate is wrong, or the
  service account is refused), the card says directory sign-in is not
  available right now. That does not count against the user. Local accounts
  keep working.
- Directory users change their password in the directory, not in NeuroWatch.

## Two-step sign-in

With **Trust the directory's own MFA** off (the default), directory users can
turn on NeuroWatch's own two-step sign-in in **≡ → Two-Step Sign-In…**, using
their directory password, exactly like local users. Those who did must then
enter a code after their password. An admin can reset it in **Users &
Permissions** (**Reset Two-Step…**).

Turn **Trust the directory's own MFA** on when your directory already asks for
a second factor (for example through your identity provider). Directory users
are then never asked for a NeuroWatch code, and cannot turn it on here.
Local accounts are not affected either way.

## Re-checks: when the directory changes

Signed-in directory users are looked up again with the service account every
**Check users again every** minutes (15 by default):

- **Turned off, deleted, or no longer in a listed group:** their sessions end
  at once, and the audit log records **Directory session ended** with the
  reason.
- **Role or cameras changed:** their sessions get the new role and cameras.
- **The directory cannot be asked** (unreachable, a certificate or
  service-account problem, an answer NeuroWatch cannot read): their sessions
  are kept, and they are tried again at the next check. If the directory has
  not confirmed a user for **three** check intervals in a row, their sessions
  end. With the default 15 minutes, a directory that stays unreachable ends
  directory sessions after 45 minutes (at most half a minute later). Local
  accounts are never affected.

Turning directory sign-in off (or sign-in altogether) ends every directory
session at once. Every session, local or directory, still ends after 12 hours
without use.

## Audit log

The audit log records directory sign-ins (**Signed in** or **Sign-in failed**,
with `"method": "ldap"` and the reason, for example `wrong_password`,
`unknown_user`, `account_disabled`, `no_mapped_group`, `empty_password`,
`locked_out` or `directory_unreachable`), **Directory settings changed** (which
settings changed, never their values or the password), **User changed** when a
re-check changes someone's role, and **Directory session ended**.

For a user with two-step sign-in, the sign-in is recorded when the code is
checked, not at the password: **Signed in** with `"second_step": true`, or
**Sign-in failed** with the reason (`wrong_code`, `challenge_invalid` for a
code that came too late or after the sign-in ended, `locked_out`…). A password
whose code never comes leaves no entry. An older app that cannot ask for the
code is refused with `second_step_not_supported`.

## Troubleshooting

- **"…is not signed by a trusted certificate authority"**: choose the
  directory's CA certificate file, or enter the server certificate's
  fingerprint.
- **"…does not name the address entered"**: use the name in the server's
  certificate (not its IP address), or enter its fingerprint.
- **"…is self-signed"**: enter its fingerprint.
- **"The service account was refused"**: check the bind DN and type the bind
  password again.
- **"No such user in the directory"** in a test: check the base DN, the user
  filter and the name attributes.
- **A user signs in but has the wrong role**: test their name with **Test
  Connection** to see their groups and the role they get; check the order and
  spelling of the group rows.
