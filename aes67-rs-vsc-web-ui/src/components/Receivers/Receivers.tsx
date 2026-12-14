import StreamList from "../StreamList";
import { ReceiverStatus } from "../StreamStatus";
import Editor from "./Editor";

/** `select`: the ID of the receiver to show. */
export default function Receivers(props: { select?: string }) {
  return (
    <StreamList kind="rx" select={props.select}>
      {(id) => (
        <>
          <Editor id={id} />
          <ReceiverStatus id={id} />
        </>
      )}
    </StreamList>
  );
}
