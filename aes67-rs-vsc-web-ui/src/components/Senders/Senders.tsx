import StreamList from "../StreamList";
import { SenderStatus } from "../StreamStatus";
import Editor from "./Editor";

/** `select`: the ID of the sender to show. */
export default function Senders(props: { select?: string }) {
  return (
    <StreamList kind="tx" select={props.select}>
      {(id) => (
        <>
          <Editor id={id} />
          <SenderStatus id={id} />
        </>
      )}
    </StreamList>
  );
}
