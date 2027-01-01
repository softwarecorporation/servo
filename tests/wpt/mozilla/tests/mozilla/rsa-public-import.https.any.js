// META: title=Servo's RSA public-key import policy

// Servo uses the RSA library's 1024-bit minimum. This restriction is not a
// WebCrypto requirement. Both encodings describe the same 1023-bit public key.
const publicKey = {
    spki: Uint8Array.from(atob("MIGeMA0GCSqGSIb3DQEBAQUAA4GMADCBiAKBgGTGzLTMJ7jEEqVtALq8XNQ/BfLDhaTDUq9W1hJzNuEsKDcTZIiXln71n4DOEvKIreKln5ak904ikK/Wsz7VfbAGqzGjvdYJk4HDBcjp+D/x2p9qVp7X68ke3wcw2Kndw3uGyA4JwyUXCEtaykzH9jyi78xFLvTB3aIkTTlUnBE9AgMBAAE="), c => c.charCodeAt(0)),
    jwk: {
        kty: "RSA",
        n: "ZMbMtMwnuMQSpW0Aurxc1D8F8sOFpMNSr1bWEnM24SwoNxNkiJeWfvWfgM4S8oit4qWflqT3TiKQr9azPtV9sAarMaO91gmTgcMFyOn4P_Han2pWntfryR7fBzDYqd3De4bIDgnDJRcIS1rKTMf2PKLvzEUu9MHdoiRNOVScET0",
        e: "AQAB",
    },
};

for (const format of ["spki", "jwk"]) {
    promise_test(t => promise_rejects_dom(t, "DataError", crypto.subtle.importKey(
        format, publicKey[format], {name: "RSA-OAEP", hash: "SHA-256"}, true, ["encrypt"]
    )), `Reject a 1023-bit RSA public key imported as ${format}`);
}
