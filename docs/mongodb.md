[← Siesta](../README.md)

# MongoDB

A `.mongodb.js` file holds mongosh calls, as in a MongoDB playground.

<img src="mongodb.png" width="900" alt="Siesta with a .mongodb.js file: find, aggregate and updateOne statements, the documents of the find in the JSON tab">

```js
// @connection mongo-dev
// @database shop

// @name new orders
db.orders.find({ status: 'new' }, { customer: 1, total: 1 })
  .sort({ at: -1 })

db.orders.aggregate([{ $group: { _id: '$customer', n: { $sum: 1 } } }])

db.orders.updateOne({ _id: 7 }, { $set: { status: 'paid' } })
```

- **One call per statement.** A statement ends at `;` or at the end of a line, unless the next line starts with `.`.
- **Calls, not JavaScript.** Variables, functions and loops are errors. Pick the database with `// @database`, not `use`.
- **Literals:** bare keys, `'…'` strings, regexes, `ObjectId('…')`, `ISODate('…')`, `NumberLong`, `NumberDecimal`, `UUID`, `Timestamp`.
- Comments and directives start with `//`.

## Methods

| On a collection | |
|---|---|
| Read | `find` (with `.sort` `.limit` `.skip` `.projection` `.count()` `.explain()`), `findOne`, `aggregate`, `countDocuments`, `estimatedDocumentCount`, `distinct`, `getIndexes`, `stats` |
| Write | `insertOne`, `insertMany`, `updateOne`, `updateMany`, `replaceOne`, `deleteOne`, `deleteMany`, `findOneAndUpdate` / `Replace` / `Delete`, `createIndex`, `dropIndex(es)`, `drop`, `renameCollection` |

| On the database | |
|---|---|
| `db.` | `runCommand`, `adminCommand`, `getCollectionNames`, `getCollectionInfos`, `createCollection`, `dropDatabase`, `stats`, `version`, `serverStatus` |
| `show` | `dbs`, `collections`, `users` |

## Connection

```jsonc
// ~/.config/siesta/connections/mongo-dev.json
{ "driver": "mongodb", "url": "mongodb+srv://app@cluster0.example.net/shop" }
```

- A `mongodb://user:password@host:27017/db?appName=x` or `mongodb+srv://user:password@host/db` URL fills the form's fields.
- The form's **Protocol** picks `mongodb://` or `mongodb+srv://`. SRV has no port: the servers and their ports come from DNS.
- **Options** takes the driver's URL options: `appName=x&directConnection=true&authSource=admin`. With SRV or options the file holds `"url": "mongodb+srv://<host>/?<options>"` instead of `host` / `port`.
- A URL with several hosts stays as the URL. Its password moves to the encrypted password.
- `ssl.mode` sets TLS. `ssl.cert` is one PEM file with the certificate and key.

## Results

- Documents become rows. Nested documents and arrays stay JSON; an ObjectId shows its hex, a date its ISO time.
- Results open in the **JSON** tab. **Raw** shows the documents as extended JSON, with their types (`$oid`, `$date`, `$numberDecimal`).
- `find` and `aggregate` page on the server, unless the statement sets `.limit()` / `.skip()`. The column sort and filters go into the command.
- Writes report how many documents changed.

## Safety

- Reading methods, `show` and reading commands (`ping`, `find`, `count`, `listCollections`, …) are reads. Everything else writes.
- An `$out` or `$merge` stage makes an aggregation a write.
- `protected` and `read_only` work as for SQL. `read_only` is checked only in Siesta.
- Cancel drops the command; MongoDB may still finish it.

## Schema

The DB tab lists the database's collections, with fields seen in sample documents and their indexes. A double click inserts `db.<collection>.find({})`; **DDL** shows `db.createCollection(…)` and `createIndex(…)` calls.

Completion uses the same schema. After `db.` it offers collections (a name like `audit-log` as `getCollection("audit-log")`). After `db.<collection>.` it offers methods, and after the call its cursor methods. Where a key goes it offers the collection's fields (`"user.name"` in quotes). A key that starts with `$` gets operators; the update argument of `updateOne` / `updateMany` gets update operators, and a pipeline element gets stages. In `aggregate`, a string that starts with `$` gets field paths. A field only rare documents have is missing: the fields come from a sample.
