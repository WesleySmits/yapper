# Diagnostiek en privacy

Yapper schrijft diagnostiek om een mislukt gesprek achteraf te kunnen
nalezen. Standaard bevat die geen sleutels, audio, transcripttekst,
toolargumenten of toolresultaten. Twee extra vormen zijn er alleen op verzoek,
voor een gerichte controle.

## Wat waar staat

| Wat | Waar | Standaard | Inhoud |
|---|---|---|---|
| App-log | `~/Library/Logs/T3 Voice/t3-voice.log` | aan, alleen buiten een terminal | eventtypes, toolnamen, duur, foutcodes en foutmeldingen (met herkende geheimen vervangen door `[verborgen]`) |
| Eventtrace (`T3VOICE_TRACE`) | in het app-log of op stderr | aan; `0` zet hem uit | één regel per server-event; audio en transcriptfragmenten alleen geteld |
| Toolargumenten (`T3VOICE_TRACE_ARGS`) | in het app-log of op stderr | uit | per toolaanroep de argumenten, geredigeerd en ingekort tot 300 tekens |
| Audiodump (`T3VOICE_DUMP_AUDIO`) | het opgegeven bestand | uit | de ruwe stem van de assistent (24 kHz PCM16 mono), achter elkaar |

Vanuit een terminal blijft stderr in de terminal en wordt het app-log niet
geopend. Met `T3VOICE_STARTUP_TRACE=1` of `--startup-bench` ook niet.

## Bestandsrechten

Het app-log en de audiodump zijn alleen voor de eigenaar leesbaar en
schrijfbaar (`0600`), vanaf het aanmaken. Een nog niet bestaande logmap wordt
als `0700` gemaakt; een bestaande map houdt zijn rechten.

Een bestaand bestand wordt eerst via de geopende descriptor gecontroleerd,
vóór er iets in wordt geschreven of uit wordt gewist. Het moet een gewoon
bestand van deze gebruiker zijn met één naam. Ruimere rechten worden dan eerst
naar `0600` teruggezet. Een symbolische koppeling, FIFO, map, apparaat, bestand
met een harde koppeling of bestand van een ander wordt geweigerd en niet
aangeraakt; het log blijft dan uit (stderr blijft waar het was) en de
audiodump staat uit. De melding noemt het pad niet.

Het app-log wordt bij de start geleegd als het groter is dan 2 MiB; anders
wordt eraan toegevoegd.

## Gevoelige diagnostiek aanzetten

Beide opties staan uit tenzij je ze expliciet zet, en gelden voor het proces
dat je zo start. Bij het eerste gebruik verschijnt één keer een waarschuwing in het
log, zonder pad of waarden.

- `T3VOICE_TRACE_ARGS=1` logt toolargumenten. Alleen precies `1` zet het aan;
  leeg, `0`, `true` en elke andere waarde laten het uit. Argumenten kunnen
  bevatten wat de gebruiker zei. Ze worden eerst door de bestaande
  geheimenredactie gehaald en dan ingekort.
- `T3VOICE_DUMP_AUDIO=<bestand>` voegt de ontvangen assistentaudio toe aan dat
  bestand. Een lege waarde zet het uit. Het bestand wordt niet geleegd: een
  volgende controle voegt toe. De map moet al bestaan.

Uitzetten: start Yapper opnieuw zonder deze variabelen (of met
`T3VOICE_TRACE_ARGS` ongelijk aan `1`).

## Opruimen

Stop Yapper en verwijder dan het bestand zelf, bijvoorbeeld
`rm -- "$HOME/Library/Logs/T3 Voice/t3-voice.log"` of het audiodumpbestand dat
je zelf koos. De app maakt bij de volgende start een nieuw, privé log aan.
Verwijder de map niet met `rm -r` als je niet zeker weet wat erin staat.

## Beperkingen

- De redactie herkent bekende vormen van geheimen (providerprefixen, JWT's,
  `key=value`-toewijzingen, `Authorization`-waarden, private keys). Een
  geheim in een onbekende vorm kan in argumenten of foutmeldingen
  doorkomen; zet `T3VOICE_TRACE_ARGS` daarom alleen kort aan.
- Een audiodump bevat altijd de gesproken inhoud van het gesprek; redactie is
  daar niet mogelijk.
- Alleen het laatste deel van het pad wordt tegen symbolische koppelingen
  beschermd. Mappen erboven zijn de keuze van de gebruiker.
- Rechten van een bestaand log uit een oudere versie worden pas bij de
  volgende start buiten een terminal naar `0600` teruggezet. Kopieën die al
  ergens anders staan (back-ups, crashrapporten) vallen hierbuiten.
- Wat via stderr naar een terminal gaat, volgt de rechten van die terminal of
  het doel waar je het naartoe stuurt.
