# Relais MagicPlus

Boîte aux lettres sur Internet pour les appareils MagicPlus qui ne se voient pas sur le réseau
local : messages, médias et comptes, **chiffrés de bout en bout par les appareils**. Le relais ne
voit jamais le contenu des messages et des fichiers, ni les mots de passe ; il voit seulement qui
écrit à qui, quand, et la taille des paquets.

Il est joint par **Cloudflare Tunnel** : aucune connexion entrante n'est ouverte sur la machine
qui l'héberge (le tunnel est une connexion sortante).

- Adresse publique : `https://magicplus-gateway01.iptron.xyz` (tunnel `magicplus-gateway01`).
- Le relais écoute en local sur le port 8787 ; le tunnel y envoie le trafic.

## Héberger avec Docker (serveur maison ou VM)

Il faut Docker et Docker Compose (Linux x86 ou ARM, Windows ou Mac avec Docker Desktop).

```sh
git clone https://github.com/magicplus-app/magicplus
cd magicplus/relais
cp .env.example .env      # puis y coller le jeton du tunnel : TUNNEL_TOKEN=…
docker compose up -d --build
```

- Le relais est compilé sur la machine (premier lancement : quelques minutes).
- `cloudflared` relie le tunnel ; il partage le réseau du relais, qui n'a aucun port publié.
- Vérifier : `curl https://magicplus-gateway01.iptron.xyz/v1/info`.
- Journaux : `docker compose logs -f`. Arrêt : `docker compose down` (les données restent).
- Mise à jour : `git pull` puis `docker compose up -d --build`.

**Jeton du tunnel** : Cloudflare Zero Trust → Réseaux → Tunnels → `magicplus-gateway01` →
Configurer → commande d'installation (la longue valeur après `--token`). C'est un secret : il
ne va que dans `.env`, jamais dans le dépôt.

**Un seul hébergement à la fois** : deux relais sur le même tunnel auraient chacun leurs propres
données (les messages déposés sur l'un ne seraient pas sur l'autre).

## Héberger sans Docker (Linux, systemd)

Sur une VM Ubuntu/Debian, dans le dossier `relais/` :

```sh
sh deploy/install.sh                       # installe Rust si besoin, compile, service systemd
sudo cloudflared service install <jeton>   # relie le tunnel (paquet cloudflared de Cloudflare)
```

Le service `magicplus-relais` tourne dans un bac à sable (`deploy/magicplus-relais.service`)
sous l'utilisateur `magicplus`, avec ses données dans `/srv/magicplus/data`.

## Données et sauvegarde

Dans le volume Docker `magicplus-relais-data` (ou `/srv/magicplus/data`) :

| Fichier | Contenu |
| --- | --- |
| `relais.db` | appareils (clés publiques), comptes (empreintes, coffres chiffrés, listes d'appareils signées), messages en attente (chiffrés), index des médias |
| `blobs/` | médias déposés (chiffrés) |
| `cle-relais` | clé X25519 du relais (sessions des appareils) — à garder secrète |

Sauvegarder ce dossier suffit (relais arrêté, ou copie de `relais.db` avec `sqlite3 .backup`).
Sans la clé du relais, les appareils rouvrent simplement une session ; sans la base, les comptes
sont perdus (les coffres n'y sont que chiffrés, mais il faut les avoir).

## Limites

Messages : 4 Mo par paquet, gardés jusqu'au relevé (30 jours au plus), 256 Mo en attente par
appareil. Médias : 2 Go par fichier, 5 Go par appareil, gardés 90 jours. Comptes : 10 essais de
mot de passe ratés par quart d'heure, 32 appareils par compte.
