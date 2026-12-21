# Lokaal profiel (buiten Git)

Persoonlijke instellingen van de eigenaar staan niet in de broncode maar in een
optioneel lokaal profiel:

- de Notion-pagina die read-only naar `memory.md` wordt gesynchroniseerd;
- de titel van die pagina (alleen ter herkenning; Yapper gebruikt en logt hem
  niet);
- de aliasgroepen die van een geldige focussectie in `memory.md` focusprojecten
  maken (prioriteitsregel 4 van de thread-index);
- de aanspreeknaam waarmee de prompts de eigenaar noemen (`owner_name`);
- de voorkeurstaal voor interface, prompts en gesproken antwoorden (`locale`;
  zie `docs/localization.md`).

Pad: `~/.config/t3-voice/profile.json`, overschrijfbaar via
`T3VOICE_PROFILE_PATH`. Het bestand hoort niet in Git en bevat geen tokens:
die blijven in de Keychain (`--set-notion-token`) of in `T3VOICE_NOTION_TOKEN`.

## Zonder profiel

Ontbreekt het profiel, of is het ongeldig, dan draait Yapper veilig door:

- geen Notion-sync (er is geen ingebouwde standaardpagina, en zonder pagina
  wordt ook geen token opgevraagd);
- geen focusprojecten uit aliassen; de focusregel en de rest van `memory.md`
  blijven gewoon werken;
- de prompts spreken neutraal over "de gebruiker";
- handmatige instellingen werken ongewijzigd: `T3VOICE_NOTION_MEMORY_PAGE_ID`,
  `T3VOICE_FOCUS_PROJECTS`, `T3VOICE_MEMORY_PATH` en de overige variabelen.

Een ongeldig profiel wordt in zijn geheel genegeerd, nooit half toegepast. De
log noemt alleen het soort probleem (bijvoorbeeld onbekend veld, ongeldige
pagina-ID of te ruime rechten), nooit een waarde.

## Voorrang

| Instelling | Volgorde |
| --- | --- |
| Notion-pagina | `T3VOICE_NOTION_MEMORY_PAGE_ID`, dan `notion_memory_page_id`, anders uit |
| Focusprojecten | afgeleid met `focus_project_aliases`, samengevoegd met `T3VOICE_FOCUS_PROJECTS` |
| Aanspreeknaam | `owner_name`, anders neutraal `de gebruiker` |
| Taal (`locale`) | `T3VOICE_LOCALE`, dan `locale` in `profile.json`, dan systeemtaal, anders `en` |

## Formaat

Alleen fictieve voorbeeldwaarden:

```json
{
  "version": 1,
  "notion_memory_page_id": "0123456789abcdef0123456789abcdef",
  "notion_memory_page_title": "Example Owner | AI Memory",
  "focus_project_aliases": [
    { "triggers": ["acme", "acme shop"], "names": ["Acme", "Acme Shop"] },
    { "triggers": ["harbor crm"], "names": ["Harbor CRM", "harbor-crm"] }
  ],
  "owner_name": "Alex",
  "locale": "nl"
}
```

Regels:

- `version` is verplicht en is `1`. Onbekende velden worden geweigerd.
- Alle andere velden zijn optioneel; `{"version": 1}` is een geldig, leeg
  profiel.
- `notion_memory_page_id`: 32 hexadecimale tekens, met of zonder streepjes.
- `owner_name`: hoe de live-, backend- en kaartprompts de eigenaar noemen.
  Maximaal 40 tekens: letters, spaties, `-`, `'`, `’` en `.`, met minstens
  één letter; witruimte wordt samengevoegd. Leestekens als `<`, `>`, `:`,
  accolades, cijfers en regeleinden worden geweigerd, zodat de naam geen
  prompt kan sturen. De bevestigingscontrole en toolresultaten gebruiken altijd
  het neutrale label `Gebruiker`. Een andere naam laat bestaande kaartjes
  geldig (hij hoort niet bij de kaartcontext); nieuwe kaartjes gebruiken hem.
  Let op: een oudere T3 Voice kent dit veld niet en negeert dan het hele
  profiel.
- `locale`: optionele taalcode uit de 12 ondersteunde talen (`nl`, `en`, `de`,
  `es`, `fr`, `ja`, `ko`, `pl`, `pt-BR`, `ru`, `sv`, `zh`; regionale tags zoals
  `nl-NL` of `pt_br` worden genormaliseerd). Let op: een oudere T3 Voice kent
  dit veld niet en negeert dan het hele profiel (net als bij `owner_name`). Zie
  `docs/localization.md` voor voorrang, fallback en integratiepunten.
- Elke aliasgroep heeft minstens één trigger en één naam. Komt een trigger
  (hoofdletterongevoelig, op woordgrenzen) voor in een geldige focussectie, dan
  worden alle namen van die groep focusprojecten.
- Het bestand moet een gewoon bestand zijn met rechten `600` (geen lees- of
  schrijfrechten voor groep of anderen); anders wordt het genegeerd. Maximaal
  64 KiB.

Controleren zonder waarden te tonen:

```sh
t3-voice --profile-status
```

## Migratie vanuit een oudere versie

Dit geldt alleen voor installaties van vóór de gepubliceerde versie. De
gepubliceerde bron bevat die oudere versies niet; een nieuwe installatie maakt
het profiel zelf aan zoals hierboven beschreven.

Oudere versies hadden de pagina-ID, de paginatitel en de aliastabel vast in
`app/src/memory.rs`. `--migrate-profile` leest precies die drie dingen uit een
oude `memory.rs` en maakt er eenmalig het profiel van:

- leest een bestand of stdin (`-`), nooit het netwerk;
- neemt geen tokens en geen geheugeninhoud over;
- maakt de map met rechten `700` als die nog niet bestaat en weigert een
  bestaande map die voor groep of anderen open staat;
- maakt het bestand exclusief aan met rechten `600` en overschrijft nooit een
  bestaand profiel;
- leest het resultaat terug en vergelijkt het;
- toont alleen aantallen.

### Op een tweede Mac

Alleen op een Mac met een eigen, oudere checkout waarvan de geschiedenis de
oude `app/src/memory.rs` nog bevat. In de gepubliceerde bron bestaat die
commit niet; gebruik daar het oude bestand zelf (`--migrate-profile <bestand>`).

```sh
cd <oudere-checkout>
git fetch
# De laatste versie van memory.rs vóór het profiel: de ouder van de commit die
# app/src/profile.rs toevoegde.
old="$(git log --format=%H --diff-filter=A -1 -- app/src/profile.rs)^"

# 1. Proefrun: niets geschreven, alleen aantallen.
git show "$old:app/src/memory.rs" | cargo run --locked -p t3-voice -- --migrate-profile - --dry-run

# 2. Echt aanmaken (weigert als het profiel al bestaat).
git show "$old:app/src/memory.rs" | cargo run --locked -p t3-voice -- --migrate-profile -

# 3. Controleren.
cargo run --locked -p t3-voice -- --profile-status
```

Verwacht bij stap 1 en 3 dezelfde aantallen als op de eerste Mac. Gebruik op
die Mac `T3VOICE_PROFILE_PATH` alleen als het profiel bewust ergens anders moet
staan; zet dezelfde variabele dan ook voor de app.

Bestaat er al een profiel, dan stopt de migratie zonder iets te wijzigen.
Verplaats het bestaande profiel zelf als je opnieuw wilt migreren.
