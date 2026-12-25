import Product from "./(site)/home";
import Workspace from "./console/page";

export default function Home() {
  return process.env.PGARBOR_SURFACE === "site" ? <Product /> : <Workspace />;
}
