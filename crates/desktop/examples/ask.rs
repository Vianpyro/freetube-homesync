//! Opens the address box and prints the answer: a manual check of the dialog, not shipped.
fn main() {
    let answer =
        ftsync_desktop::dialog::input("Adresse du serveur de synchronisation :", "https://");
    println!("{answer:?}");
}
