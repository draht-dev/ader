import { oldLog } from "./legacy";

export const FREE_SHIPPING_FROM = 5000;

export function shippingCents(subtotalCents: number, country: string): number {
  const cost = subtotalCents >= FREE_SHIPPING_FROM ? 0 : country === "DE" ? 495 : 1290;
  oldLog("shipping.quote", country, cost);
  return cost;
}
