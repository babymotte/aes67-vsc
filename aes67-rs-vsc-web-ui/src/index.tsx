/* @refresh reload */
import { render } from "solid-js/web";
import "./index.css";
import { Route, Router } from "@solidjs/router";
import App from "./App";
import { Worterbuch } from "./worterbuch";
import { VscState } from "./vscState";
import { Monitoring } from "./monitoring";
import { ThemeApplier } from "./theme";

const wrapper = document.getElementById("root");

if (!wrapper) {
  throw new Error("Wrapper div not found");
}

render(
  () => (
    <>
      <Worterbuch />
      <VscState />
      <Monitoring />
      <ThemeApplier />
      <Router>
        <Route path="/" component={() => <App page="overview" />} />
        <Route
          path="/tx/:id?"
          component={(props) => <App page="tx" streamId={props.params.id} />}
        />
        <Route
          path="/rx/:id?"
          component={(props) => <App page="rx" streamId={props.params.id} />}
        />
        <Route path="/routing" component={() => <App page="routing" />} />
        <Route path="/clock" component={() => <App page="clock" />} />
        <Route path="/config" component={() => <App page="config" />} />
        <Route path="/about" component={() => <App page="about" />} />
        <Route path="*" component={() => <App page="overview" />} />
      </Router>
    </>
  ),
  wrapper
);
