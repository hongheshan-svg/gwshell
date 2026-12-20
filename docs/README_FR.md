<div align="center">

# 🐚 GWShell

**Un gestionnaire SSH / Terminal multiplateforme moderne**

[![Build & Release](https://github.com/hongheshan-svg/gwshell/actions/workflows/build.yml/badge.svg)](https://github.com/hongheshan-svg/gwshell/actions)
[![GitHub Release](https://img.shields.io/github/v/release/hongheshan-svg/gwshell?include_prereleases)](https://github.com/hongheshan-svg/gwshell/releases)
[![License](https://img.shields.io/github/license/hongheshan-svg/gwshell)](../LICENSE)

[English](../README.md) | [简体中文](README_ZH.md) | [日本語](README_JA.md) | [한국어](README_KO.md) | [Español](README_ES.md) | **Français** | [Deutsch](README_DE.md) | [Русский](README_RU.md)

</div>

---

## ✨ Fonctionnalités

### Implémentées ✅

| Catégorie             | Fonctionnalité                            | Description                                                                                                            |
| --------------------- | ----------------------------------------- | ---------------------------------------------------------------------------------------------------------------------- |
| **SSH**               | Connexions SSH multi-onglets              | Se connecter à plusieurs serveurs simultanément                                                                        |
| **SSH**               | Authentification mot de passe / clé / MFA | Mot de passe, clé privée, TOTP/2FA                                                                                     |
| **SSH**               | Hôte de saut (-J)                         | Connexions proxy via bastion                                                                                           |
| **SSH**               | Proxies SOCKS4/5, HTTP                    | Router les connexions SSH via des proxies                                                                              |
| **SSH**               | Redirection de ports                      | Redirection de port local (tunnel SSH)                                                                                 |
| **SSH**               | Latence de connexion (ping)               | Mesure de latence TCP en temps réel                                                                                    |
| **SFTP**              | Navigateur de fichiers                    | Parcourir les systèmes de fichiers distants                                                                            |
| **SFTP**              | Téléverser / Télécharger                  | Transférer des fichiers entre local et distant                                                                         |
| **SFTP**              | Éditeur de texte intégré                  | Modifier des fichiers distants directement                                                                             |
| **Terminal**          | Terminal local                            | PowerShell, CMD, Bash, Zsh, etc.                                                                                       |
| **Terminal**          | Écran partagé                             | Dispositions 1×1, 1×2, 2×2, 2×3, 2×4                                                                                   |
| **Série**             | Console port série                        | Connexion aux appareils COM/ttyUSB                                                                                     |
| **Bureau à distance** | Contrôler un ordinateur                   | Voir et contrôler un autre ordinateur exécutant GWShell, avec son, presse-papiers, fichiers et plusieurs écrans        |
| **Bureau à distance** | Autoriser le contrôle                     | Désactivé par défaut ; mot de passe permanent ou à usage unique ; Windows, macOS et Linux (X11 ; Wayland expérimental) |
| **Bureau à distance** | Accès sans surveillance                   | Service Windows facultatif qui atteint aussi l'écran de connexion                                                      |
| **AI**                | Gestion des fournisseurs                  | Configurer et changer les fournisseurs AI CLI                                                                          |
| **UI**                | Thème sombre / clair                      | Détection automatique du système                                                                                       |
| **UI**                | i18n (English, 中文)                      | Interface bilingue complète                                                                                            |
| **Données**           | Persistance SQLite                        | Stockage local des sessions et paramètres                                                                              |
| **Mise à jour**       | Mise à jour automatique                   | Vérification et installation des mises à jour dans l'app                                                               |

### Planifiées 🚧

Connexions RDP, Telnet, visionneuse VNC, synchronisation de fichiers, gestionnaire de snippets, enregistrement de sessions, i18n multilingue, glisser-déposer d'onglets, import SSH config, système de plugins

---

## 📦 Télécharger

Téléchargez l'installateur ou la version portable pour votre plateforme depuis [la dernière version](https://github.com/hongheshan-svg/gwshell/releases/latest).

---

## 🙏 Remerciements

- [Tauri](https://tauri.app/), [xterm.js](https://xtermjs.org/), [Tabby](https://github.com/Eugeny/tabby), [WindTerm](https://github.com/nicedayzhu/WindTerm)

## 📄 Licence

[AGPL-3.0-only](../LICENSE) © GWShell Contributors
