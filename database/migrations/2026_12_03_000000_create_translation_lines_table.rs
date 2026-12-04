use laravel::db::AnyTransaction;

pub async fn migrate(tx: &mut AnyTransaction<'_>) -> laravel::Result<()> {
    tx.schema()
        .create("translation_lines", |table| {
            table.id();
            table.string("namespace").length(100).default("*");
            table.string("group").length(100);
            table.string("key").length(500);
            table.json("source").nullable();
            table.json("text").nullable();
            table.timestamps();
            table.unique(["namespace", "group", "key"]);
        })
        .await?;
    Ok(())
}
