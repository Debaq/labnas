//! Radios por internet: permisos, filtro de URL y favoritas (sin tocar el directorio)

use serde_json::json;

use super::harness::Server;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn radios_propias_y_favoritas() {
    let s = Server::start().await;
    let admin = s.admin().await;
    let ana = s.user(&admin, "ana", "observador").await;
    let aud = s.user(&admin, "auditora", "auditor").await;

    // La URL la abre el NAS: nada de la red local
    for url in ["http://192.168.1.5/live", "http://127.0.0.1:8000/", "file:///etc/passwd", "http://localhost/x"] {
        let r = s.post("/api/music/radios/custom", &admin, json!({ "name": "X", "url": url })).await;
        assert_eq!(r.status, 400, "{url}");
    }
    // Radio propia: solo quien gestiona Musica
    let body = json!({ "name": "  Radio del lab  ", "url": "http://1.1.1.1:8000/live" });
    assert_eq!(s.post("/api/music/radios/custom", &ana, body.clone()).await.status, 403);
    let r = s.post("/api/music/radios/custom", &admin, body).await;
    assert_eq!(r.status, 200);
    let st = r.json();
    let uuid = st["uuid"].as_str().unwrap().to_string();
    assert!(uuid.starts_with("custom-"));
    assert_eq!(st["name"], "Radio del lab");

    // Todos la ven en favoritas
    let saved = s.get("/api/music/radios/saved", &aud).await.json();
    assert_eq!(saved["favorites"][0]["uuid"], uuid.as_str());
    // Quitarla: quien la puso o un gestor
    assert_eq!(s.delete(&format!("/api/music/radios/favorites/{uuid}"), &ana).await.status, 403);
    // Ver no alcanza para poner musica
    assert_eq!(s.post("/api/music/radios/play", &aud, json!({ "uuid": uuid })).await.status, 403);
    assert_eq!(s.delete(&format!("/api/music/radios/favorites/{uuid}"), &admin).await.status, 204);
    assert_eq!(s.get("/api/music/radios/saved", &ana).await.json()["favorites"], json!([]));

    // Validaciones antes de salir a internet
    assert_eq!(s.get("/api/music/radios/search?country=CHL", &ana).await.status, 400);
    assert_eq!(s.post("/api/music/radios/play", &ana, json!({ "uuid": "../x" })).await.status, 400);
    assert_eq!(s.post("/api/music/radios/play", &ana, json!({ "uuid": "custom-no-existe" })).await.status, 404);
}
