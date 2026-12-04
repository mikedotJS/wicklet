# Avancement

Statuts : **Testé** (testé et fonctionnel) · **Non testé** (implémenté mais non
testé) · **À faire** · **En cours** · **Bloqué**.

## Matrice de conformité à SPEC.md

| Exigence | Statut | Preuve / remarque |
| --- | --- | --- |
| Hôte Rust, QuickJS-ng (`rquickjs`), Tokio + Hyper HTTP/1.1 | Testé | `tests/e2e/` |
| `export default app` Hono non modifié | Testé | `tests/apps/`, `example/` |
| `Request`, `Response`, `Headers`, `URL`, `URLSearchParams` | Testé | `e2e/http.rs`, `apps/src/web.ts` (écart : classes en JS, voir DECISIONS) |
| `TextEncoder`/`Decoder`, streams, `FormData`, `Blob`, `File` | Testé | idem |
| `console`, timers, `queueMicrotask`, `atob`/`btoa`, `structuredClone` | Testé | idem |
| `AbortController`, `AbortSignal` | Testé | idem |
| `crypto.getRandomValues`, `randomUUID`, `subtle` SHA-256/HMAC/PBKDF2 | Testé | vecteurs connus, `hono/jwt`, cookies signés |
| Absence de `node:*`, `process`, `Buffer`, `require`, WebAssembly | Testé | `apps/src/web.ts` (`absent`), `check` |
| Corps de requête et de réponse en flux | Testé | arrivée incrémentale vérifiée ; petits corps (≤ 64 Kio) lus d'avance |
| SQLite embarqué, `query`/`batch`, WAL, base non partagée | Testé | `e2e/bindings.rs` |
| Drizzle `sqlite-proxy` (CRUD, `get`, `batch`, `transaction`) | Testé | idem |
| Argon2id (`hash`/`verify`, paramètres configurables) | Testé | `e2e/http.rs` |
| `fetch` sortant : allowlist, délai, taille maximale, redirections | Testé | amont local ; HTTPS réel vérifié à la main le 2026-12-04 (example.com, macOS et Linux musl statique), sans test automatisé |
| Service bindings en mémoire | Testé | |
| Config TOML, routage hôte puis chemin | Testé | dont l'exemple exact de la spec |
| Pool d'instances, file d'attente, 503 | Testé | |
| Limite mémoire, recyclage, isolation entre services | Testé | dont saturation du tas autour des API natives |
| `ctx.waitUntil()` | Testé | |
| `serve`, `serve --watch`, `check`, `compile`, `run` | Testé | `e2e/lifecycle.rs` |
| Bytecode embarqué par `compile` | Testé | macOS arm64, Linux x86_64 et aarch64 |
| Rechargement `SIGHUP` sans perte de requêtes | Testé | 900 rechargements : mémoire en palier, 0 fuite (`leaks`) |
| Arrêt propre `SIGTERM`/`SIGINT` | Testé | |
| `/__runtime/metrics` sur socket d'administration | Testé | |
| Profil release (`opt-level=s`, LTO, `panic=abort`, strip) | Testé | |
| Linux x86_64 / aarch64 musl statique | Testé | conteneurs Alpine locaux (x86_64 émulé) |
| M1 | Testé | |
| M2 : tests de middlewares Hono + 10 min sous charge sans fuite | Testé | 358 tests officiels ; soak dans BENCHMARKS.md |
| M3 : inscription/connexion, migrations, CRUD | Testé | `example/`, `e2e/example.rs` |
| M4 : trois services, un runtime tué n'affecte pas les autres | Testé | `example/`, `e2e/resilience.rs` |
| Objectifs au repos : RAM, +RAM/service, taille, démarrage | Testé | atteints (9,1 Mo, +1,3 Mo, 5,5 Mo, 9 ms, macOS arm64) |
| RAM < 10 Mo après 10 min de charge (mesure de la spec) | **Non atteint** | 11,9 Mo après, 12,9 Mo pendant (1 service, 1 instance). Essayés sans effet mesurable : un seul thread d'E/S, tampons HTTP de 16 Kio, GC plus précoce. Mémoire stable, pas de fuite |
| Comparaison Node / Bun / Deno | Testé | BENCHMARKS.md |
| CI GitHub Actions | Non testé | étapes jouées localement ; jamais exécutée sur GitHub (aucun dépôt distant) |
| Binaires de release publiés par la CI | Non testé | idem |

## Défauts ouverts

- `crypto.subtle` refuse le nom d'algorithme `ed25519` en minuscules
  (« Algorithm not supported ») alors que WebCrypto est insensible à la casse ;
  `Ed25519` fonctionne. `discord-interactions` utilise la forme minuscule et
  rejette donc toutes les signatures. À corriger avec un test de non-régression,
  en vérifiant aussi les autres noms (`hmac`, `pbkdf2`, `hash`).

## Non couvert

- Tests Hono `basic-auth` : non exécutables (le fichier de test importe le module
  Node `crypto`). Le middleware est couvert par `e2e/http.rs`.
- `hono/compress` : pas de `CompressionStream` (hors spec).
- Débit : avec une instance, 2,5 à 6 fois sous Node/Bun/Deno sur des routes
  triviales (SQLite est le cas le plus défavorable), et plus de CPU par requête.
  Aucun objectif de débit dans la spec ; non optimisé.
- Les mesures viennent d'un poste en cours d'utilisation (charge élevée, notée
  dans BENCHMARKS.md) : à refaire sur une machine dédiée.
- Benchmarks sur Linux : à faire.
- Test de charge long sur des handlers lourds : à faire.

## État initial (audit du prototype reçu)

Compilait et passait son script d'intégration, jamais exécuté par son auteur.
Défauts majeurs : corps entièrement mis en mémoire et convertis en tableaux JSON,
Web API réécrites partiellement en JS (pas de `TransformStream`, `URL` non
modifiable, `structuredClone` par JSON), dépassement mémoire non détecté s'il
était attrapé, pas de `SIGTERM`, transactions Drizzle partagées entre instances,
`ATTACH` permis, ni `compile`, `run`, `--watch`, `SIGHUP`, métriques ou
`crypto.subtle`.

## Relecture de sécurité

Cinq défauts trouvés, reproduits puis corrigés avec un test chacun : envoi lent
bloquant une instance, client ne lisant jamais, transaction laissée ouverte après
un délai dépassé, requête SQL non attendue verrouillant la base, en-tête `Host`
inutilisable provoquant un redémarrage. Aucun problème ouvert connu au-delà des
limites listées dans README (« Security limits »).

## Dernière vérification (2026-12-04)

Depuis un clone neuf, macOS arm64 : `cargo fmt --check`, `cargo clippy
--all-targets -- -D warnings`, `cargo test --locked`, `cargo test --release`
(6 tests unitaires + 36 de bout en bout), 358 tests Hono, typage de l'exemple,
`src/js/runtime.js` à jour : tout vert. Mêmes 42 tests verts sur Linux aarch64
musl et x86_64 musl (émulé).

Problèmes non résolus : aucun bloquant. Le test « client qui ne lit jamais » dure
45 s, car le noyau relance le délai d'écriture en agrandissant son tampon.

## Prochaines actions

1. Créer le dépôt GitHub et faire passer la CI (décision du propriétaire).
2. Mesurer RAM et débit sur Linux (cible de déploiement) ; ramener la RAM sous
   charge sous 10 Mo (profiler l'allocateur).
3. Profiler le chemin d'une requête (passages entre threads, construction des
   `Headers`).
4. Suivre les sorties stables des crates LLRT et retirer les versions épinglées.
