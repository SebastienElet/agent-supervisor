# agent-supervisor

Superviseur local déterministe des agents de développement. À terme, il ne
réveillera Grok Bot que lorsqu'une décision est nécessaire.

Ce socle expose trois commandes :

- `route` : choisir un agent selon les quotas disponibles ;
- `digest` : résumer l'activité des dépôts ;
- `run` : comparer l'état observé et produire les décisions nécessaires.

Elles restent à implémenter : chacune écrit `<commande>: not implemented yet`
sur stderr et termine avec le code 1. `cargo run --locked -- --help` affiche l'aide.

Rust 1.98.1 avec rustfmt et Clippy est épinglé dans `rust-toolchain.toml`.
Depuis la racine du dépôt :

```sh
cargo test --locked
```

Lint :

```sh
cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings
```

La CI exécute ces vérifications sous Linux ; les gates Rust et workflows tournent
en parallèle selon les chemins modifiés, puis le check `ci` agrège leurs résultats.

Le [Projet GitHub](https://github.com/users/SebastienElet/projects/1) suit le plan v4
« Grok Bot, coordinateur de tes agents », dont les étapes sont décrites dans les
[issues](https://github.com/SebastienElet/agent-supervisor/issues).
