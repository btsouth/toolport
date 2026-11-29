import type { Registry } from "@/lib/types";

/** What still uses an access set, for the confirmation before deleting it: clients
 * connected with it, scoped HTTP clients, and project folders routed to it. Each
 * would see no servers once it is gone, since a dangling reference fails closed.
 * Matches `registry_controller::access_set_references`, which GTK uses. */
export function accessSetReferences(registry: Registry, profileId: string): string[] {
  const profile = registry.profiles.find((p) => p.id === profileId);
  if (!profile) return [];
  const asciiLower = (value: string) => value.replace(/[A-Z]/g, (ch) => ch.toLowerCase());
  const resolveCanonicalId = (reference: string | undefined): string | null => {
    const value = (reference ?? "").trim();
    if (value === "") return null;
    const byId = registry.profiles.find((p) => p.id === value);
    if (byId) return byId.id;
    const lower = asciiLower(value);
    const byName = registry.profiles.filter((p) => asciiLower(p.name) === lower);
    return byName.length === 1 ? byName[0].id : null;
  };
  const uses = (reference: string | undefined) =>
    resolveCanonicalId(reference) === profile.id;
  const clients = Object.entries(registry.clientScopes ?? {})
    .filter(([, scope]) => uses(scope))
    .map(([client]) => client)
    .sort();
  const http = (registry.httpClients ?? [])
    .filter((client) => uses(client.profile))
    .filter((client) => {
      const managed = client.id.startsWith("client:") ? client.id.slice(7) : null;
      return managed === null || !clients.includes(managed);
    })
    .map((client) => (client.label.trim() ? client.label : client.id));
  const folders = (registry.folderProfiles ?? [])
    .filter((folder) => uses(folder.profile))
    .map((folder) => folder.path);
  return [...clients, ...http, ...folders];
}
