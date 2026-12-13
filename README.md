# Ondelya pour Windows et Linux

Une application de musique de bureau : recherche, tops, import de playlists par
lien (YouTube, Spotify, Deezer), paroles, et AutoMix calé sur le rythme.

## Télécharger

**[Télécharger l'installateur](https://github.com/gabter38/ondelya/releases/latest/download/Ondelya-Setup.exe)** (Windows 10 ou 11, 64 bits)

Lance `Ondelya-Setup.exe` : l'application s'installe pour ton compte, sans droits
d'administrateur, avec un raccourci dans le menu Démarrer. Elle n'est pas signée : Windows peut
afficher un avertissement au premier lancement.

Une version sans installation est aussi disponible :
[Ondelya.exe](https://github.com/gabter38/ondelya/releases/latest/download/Ondelya.exe).

À chaque lancement, Ondelya installe automatiquement la dernière version publiée ici puis
redémarre. Chaque téléchargement est vérifié avec la somme SHA-256 de la version, et la liste des sommes
doit être signée avec la clé de l'éditeur (à partir de la 1.0.12).

### Linux

[AppImage x86_64](https://github.com/gabter38/ondelya/releases/latest/download/Ondelya-x86_64.AppImage) ·
[AppImage aarch64](https://github.com/gabter38/ondelya/releases/latest/download/Ondelya-aarch64.AppImage)

Rends le fichier exécutable (`chmod +x`), puis lance-le.

## Code signing policy

Free code signing provided by [SignPath.io](https://about.signpath.io), certificate by
[SignPath Foundation](https://signpath.org). *Application pending: current releases are not
signed yet.*

- Committer, reviewer and release approver: [gabter38](https://github.com/gabter38)
- Privacy policy: [docs/ONDELYA-PRIVACY.md](docs/ONDELYA-PRIVACY.md)

## Comptes Spotify

À la connexion, Ondelya copie les playlists et les titres likés du compte, puis les lit avec
YouTube Music. Les changements faits dans Ondelya ne sont pas renvoyés vers Spotify. Se
reconnecter à Spotify ajoute les nouvelles playlists sans toucher à celles déjà copiées. Un
compte Premium configuré avec Soloist reste sur Spotify.

## Écouter sur un autre appareil

Deux copies d'Ondelya qui portent le même code de liaison se voient dans la liste des
appareils, partout dans le monde. Copie le fichier `%APPDATA%\ondelya\liaison.txt` du premier
ordinateur sur le second, puis relance Ondelya. Les messages passent par un relais public
(broker.emqx.io) et sont chiffrés. Ce code donne le contrôle de la lecture : garde-le secret.

## Autres plateformes

- Android : [gabter38/ondelya-android](https://github.com/gabter38/ondelya-android)

## Compiler

Il faut Rust, les outils C++ de Visual Studio et CMake.

```powershell
cargo build --release --locked -p sonora
```

## Publier une version

1. Augmenter `version` dans `Cargo.toml` et dans `Cargo.lock`.
2. Écrire `notes/<version>.md` : ce que la version corrige et ce qu'elle ajoute.
3. Envoyer les changements sur la branche `publication`. GitHub compile et publie la version en
   préversion, que les copies installées ignorent.
4. Après essai, la signer et la passer en version stable : `scripts/signer.sh <version> --stable`,
   puis avancer `main`. Il faut la clé privée (`~/.config/ondelya-signature/cle-privee.pem`) : sans
   signature, les copies installées refusent la mise à jour. Garde une sauvegarde de cette clé
   hors de GitHub.

## Origine et licence

Ondelya est une version modifiée de [Sonora](https://github.com/sonorahq/sonora) (version
0.51.0), modifiée à partir de novembre 2026 : nouveau nom et logo, tops, import par lien,
recherche en haut de la fenêtre, AutoMix et mise à jour automatique. Le README d'origine est
dans [README.sonora.md](README.sonora.md).

Distribuée sous licence [GPL-3.0](COPYING). AutoMix s'appuie sur
[beat-this-rs](https://github.com/danigb/beat-this-rs) (MIT, modèle dans
`crates/engine/models`) et [timestretch](https://github.com/robmorgan/timestretch-rs) (MIT).

Ondelya n'est affiliée ni à Spotify, ni à YouTube, ni à Deezer.
