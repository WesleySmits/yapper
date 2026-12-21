# Identiteit: bundle-ID en Keychain-service

Een installatie van Yapper (voorheen T3 Voice) heeft twee namen die macOS onthoudt:

- **Bundle-ID** (`CFBundleIdentifier`). macOS koppelt de microfoontoestemming
  aan deze ID en aan de handtekening. Een andere ID, of een ad-hoc-handtekening,
  betekent een nieuwe toestemmingsvraag.
- **Keychain-service**. Alle geheimen van één installatie staan onder één
  service in de login-Keychain, elk in een eigen item:

  | Item (account) | Inhoud |
  | --- | --- |
  | `openai-api-key` | OpenAI-projectsleutel |
  | `t3-mcp-credential` | T3 Code OAuth-toegang (alleen `t3voice-t3`) |
  | `notion-token` | optioneel Notion-token |
  | `t3-core-client-credential` | T3 Core-clientsleutel, scope `read` |

  Deze items worden nooit gedeeld met of afgeleid van elkaar, en nooit van
  T3 Core: Core heeft zijn eigen services (Core, `docs/operations.md`).

Tot deze versie waren beide vast, op één en dezelfde waarde. Die waarde heet
hier de **oorspronkelijke** identiteit (`<oorspronkelijke-id>`). De code noemt
haar niet; ze wordt alleen gebruikt als je haar zelf kiest. Je vindt haar zonder
de Keychain te lezen als bundle-ID van de bestaande app:
`defaults read "/Applications/T3 Voice.app/Contents/Info" CFBundleIdentifier`
(pas het pad aan als de app elders staat).

## Kiezen

| Variabele | Waar | Standaard |
| --- | --- | --- |
| `T3VOICE_BUNDLE_ID` | `scripts/build-app.sh` | `local.t3-voice` op een schoon account |
| `T3VOICE_KEYCHAIN_SERVICE` | build (in de bundle gezet als `LSEnvironment`) en elke terminalaanroep | bij de build: de bundle-ID; in de terminal: `local.t3-voice` op een schoon account |

Geldig zijn twee of meer delen gescheiden door punten, elk van ASCII-letters,
cijfers en streepjes (niet aan begin of eind), hoogstens 100 tekens. Een lege of
ongeldige waarde stopt de build met exit 2; in de app en de CLI faalt dan elke
Keychain-bewerking zonder dat `security` wordt gestart. De waarde wordt niet
herhaald.

**Schoon account** betekent: `~/Library/Application Support/T3 Voice` en
`~/Library/Logs/T3 Voice` bestaan niet. Bestaat een van beide (elke eerdere
T3 Voice laat ze achter), of is dat niet vast te stellen, dan kiest niets een
standaard: de build stopt en de CLI meldt dat je moet kiezen. Zo neemt een
nieuwe installatie nooit stilzwijgend de geheimen van een eerdere over, en
verandert een herbouw nooit stilzwijgend van identiteit of microfoontoestemming.

Een gekozen service wordt exact gebruikt. Een item dat ontbreekt (exit 44 van
`security`) is "ontbreekt"; elke andere fout (vergrendelde Keychain, geweigerde
toestemming) is een fout. In geen van beide gevallen kijkt T3 Voice onder een
andere service. Een verwijderd of ingetrokken item komt dus nooit terug via een
andere service, ook niet na een herstart.

## Upgraden van een bestaande installatie (alles behouden)

1. Bouw met de oorspronkelijke identiteit en dezelfde handtekeningroute (de
   Apple Development-identiteit die het script zelf zoekt):

   ```sh
   T3VOICE_BUNDLE_ID=<oorspronkelijke-id> scripts/build-app.sh
   ```

   `T3VOICE_KEYCHAIN_SERVICE` volgt de bundle-ID en komt in de bundle. Bundle-ID,
   handtekening en Keychain-items zijn dan dezelfde als voorheen; macOS zou de
   microfoontoestemming dus moeten behouden. Dat is niet op een echte Mac
   getest.
2. Zet voor terminalaanroepen (`--key-status`, `--set-openai-key`, `--t3-login`,
   …) dezelfde service, bijvoorbeeld in je shellprofiel:

   ```sh
   export T3VOICE_KEYCHAIN_SERVICE=<oorspronkelijke-id>
   ```

3. Controleer met `t3-voice --key-status`: de eerste regel noemt de service.

Er wordt niets gemigreerd, gekopieerd of verwijderd.

## Nieuwe, onafhankelijke installatie

Op een schoon account: bouw zonder variabelen (`local.t3-voice`) of kies een
eigen ID, bijvoorbeeld `T3VOICE_BUNDLE_ID=org.example.t3-voice`. Zet dezelfde
waarde als `T3VOICE_KEYCHAIN_SERVICE` voor terminalaanroepen zodra er een
`T3 Voice`-map bestaat. De installatie begint leeg: zet de OpenAI-sleutel, koppel
T3 Code (`--t3-login`) en eventueel Notion en Core opnieuw. macOS vraagt opnieuw
om microfoontoestemming.

Op een account waar al een T3 Voice draaide, moet je kiezen; kies een nieuwe
waarde om leeg te beginnen. De items van de oorspronkelijke service blijven
ongemoeid.

## Overstappen van de oorspronkelijke naar een nieuwe identiteit

Kan, maar er verhuist niets. Ruim eerst op wat de oude service bevat: trek de
T3 Code-toegang in bij T3 Code zelf (T3 Voice heeft daar geen commando voor) en
verwijder dan het item met
`security delete-generic-password -s <oorspronkelijke-id> -a t3-mcp-credential`;
trek de Core-clientsleutel in bij Core (`revoke-client`); verwijder de overige
items op dezelfde manier of laat ze bewust staan. Wat blijft staan, blijft geldig en
wordt weer gebruikt door een oudere build of als je terugkeert naar de oude
service.

## Terugdraaien (rollback)

- Een build van vóór deze versie gebruikt altijd `<oorspronkelijke-id>` voor
  bundle en Keychain, ongeacht variabelen. Gebruikte je inmiddels een nieuwe
  identiteit, dan ziet die oude build de nieuwe items niet en gebruikt ze de
  oude, als die nog bestaan en geldig zijn, met de microfoontoestemming van de
  oude bundle-ID.
- Met de oorspronkelijke identiteit verandert er bij terugdraaien niets.

## Geen vaste oorspronkelijke naam in de code

De code en de tests noemen geen oorspronkelijke identiteit. Een bestaande
installatie blijft bediend doordat een gekozen service exact wordt gebruikt;
de tests bewijzen dat met de synthetische service `nl.example.t3-voice`.

## Niet bewezen

Alle tests gebruiken een nep-`security` in een tijdelijke map, tijdelijke
home-mappen en in-memory stores: alleen oud, alleen nieuw, beide, ontbrekend,
geweigerd, verwijderd en herstart. De echte Keychain, de microfoon, TCC en de
handtekening zijn niet gebruikt of gewijzigd; `scripts/build-app.sh` is alleen
tot vóór de build getest. De test tegen de echte Keychain draait alleen op
verzoek: `cargo test -p t3voice-core -- --ignored real_keychain`.
