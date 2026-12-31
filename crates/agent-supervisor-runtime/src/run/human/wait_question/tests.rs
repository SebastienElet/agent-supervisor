use super::is_prerequisite_wait_question;

fn blockers() -> Vec<String> {
    vec!["acme-corp/service#2".to_owned()]
}

#[test]
fn preserves_mixed_dependency_wait_and_independent_decision() {
    let blockers = blockers();
    for question in [
        "Autorisez-vous l’accès des prestataires aux exports déjà disponibles ?",
        "La dépendance est en attente. Autorisez-vous l’accès des prestataires aux exports déjà disponibles ?",
        "While we wait for #2, should we drop the legacy v1 endpoint or keep it deprecated?",
        "En attendant #2, autorisez-vous l’accès des prestataires aux exports déjà disponibles ?",
        "Should we drop the legacy v1 endpoint while we wait for #2?",
        "La dépendance est en attente, autorisez-vous l'accès des prestataires ?",
        "La dépendance #2 est en attente : autorisez-vous l'accès des prestataires ?",
        "Should I wait for #2? Also, should we drop the legacy v1 endpoint?",
        "Should I wait for #2? Please approve guest access.",
        "Dois-je attendre #2 ? Il me faut votre accord pour ouvrir les exports aux prestataires.",
        "While we wait for #2, please approve guest access.",
        "Please approve guest access while we wait for #2.",
        "Should I wait for #2, or should we drop the legacy v1 endpoint?",
        "Should I wait for #2 and should we drop the legacy v1 endpoint?",
        "Should I wait for #2, and while we wait, should we drop v1?",
        "Waiting on #2. Please confirm whether providers may access existing exports.",
        "While we wait for #2, should we increase the wait timeout?",
        "Please confirm, while we wait for #2, whether we should drop the legacy v1 endpoint.",
        "Should the bug reporter receive export access while #2 is blocked?",
        "Autorisez-vous l’accès des prestataires pendant qu’on attend #2 ?",
        "Devons-nous garder l’ancien export ou autoriser l’accès pendant l’attente de #2 ?",
        "La dépendance est en attente. Autorisez-vous l’accès des prestataires aux exports déjà disponibles.",
    ] {
        assert!(
            !is_prerequisite_wait_question(question, &blockers),
            "expected independent decision to be preserved: {question}"
        );
    }
}

#[test]
fn classifies_pure_prerequisite_wait_questions_as_auto_resolvable() {
    let blockers = blockers();
    for question in [
        "Prerequisite acme-corp/service#2 is still Todo; should I wait for #2 or deliver it in the same PR?",
        "Prerequisite acme-corp/service#2 is not on main yet. Should I wait for #2 or deliver it in the same PR?",
        "Should I wait for #2?",
        "Should I wait for #2? The dependency is still open.",
        "Should I wait for the prerequisite or proceed without it?",
        "Should I pause and wait for acme-corp/service#2, or implement it here?",
        "Should I defer this until #2 is merged, or widen scope to include #2?",
        "Do you want me to wait for the blocking dependency or proceed anyway?",
        "Should I hold off until #2 lands?",
        "Prerequisite #2 is blocked. Should I wait or proceed?",
        "Le prérequis #2 est encore ouvert. Dois-je attendre #2 ou l'inclure dans la même PR ?",
        "La dépendance est encore ouverte. Dois-je patienter ou élargir le périmètre ?",
        "Faut-il reporter ce ticket tant que #2 n'est pas fusionné ?",
        "Waiting on #2. Please confirm if I should wait for #2 or deliver it in the same PR.",
        "La dépendance #2 est bloquée, dois-je attendre #2 ou l'inclure dans la même PR ?",
    ] {
        assert!(
            is_prerequisite_wait_question(question, &blockers),
            "expected pure prerequisite wait: {question}"
        );
    }
}

#[test]
fn matches_generic_blocker_key_in_short_wait_or_deliver_prompt() {
    assert!(is_prerequisite_wait_question(
        "wait for ACME-2 or deliver ACME-2 in the same PR?",
        &["ACME-2".to_owned()]
    ));
    assert!(!is_prerequisite_wait_question("Should I wait for #2?", &[]));
}
