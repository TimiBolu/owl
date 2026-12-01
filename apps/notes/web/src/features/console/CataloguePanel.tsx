import { useCatalogue } from "../../api/queries";
import { Failure, Loading } from "../../components/Status";
import { Card, Heading, Muted } from "../../components/Surface";

/** The schema, relationships, indexes and functions, as Owl describes them. */
export function CataloguePanel() {
  const catalogue = useCatalogue();
  return (
    <Card aria-label="What is in the database">
      <Heading>What is in the database</Heading>
      {catalogue.isPending ? (
        <Loading what="Fetching the catalogue" />
      ) : catalogue.isError ? (
        <Failure error={catalogue.error} onRetry={() => void catalogue.refetch()} />
      ) : (
        <>
          {catalogue.data.collections.map((collection) => (
            <details key={collection.name} className="mb-1">
              <summary className="w-fit rounded-sm">
                <strong>{collection.name}</strong>
                <span className="text-[13px] text-soft"> {collection.rows.toLocaleString()} rows</span>
              </summary>
              <ul className="mt-1 mb-2 space-y-0.5 pl-4 font-mono text-[12.5px]">
                {collection.fields.map((field) => (
                  <li key={field.name}>
                    {field.name}: {field.type}
                  </li>
                ))}
                {collection.relationships.map((relationship) => (
                  <li key={relationship.name} className="text-soft">
                    .{relationship.name}: every {relationship.from} row whose {relationship.by} is this
                  </li>
                ))}
                {collection.indexes.map((index, at) => (
                  <li key={at} className="text-good">
                    {index.kind} index on {index.fields.join(", ")}
                  </li>
                ))}
              </ul>
            </details>
          ))}
          {catalogue.data.functions.length > 0 && (
            <p className="mt-2 text-[13px]">
              Stored functions:{" "}
              <span className="font-mono text-[12.5px]">
                {catalogue.data.functions.map((each) => each.signature).join(", ")}
              </span>
            </p>
          )}
          <Muted className="mt-1">{catalogue.data.builtin.length} built-in functions.</Muted>
        </>
      )}
    </Card>
  );
}
