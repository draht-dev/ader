import assert from "node:assert/strict";
import test from "node:test";
import { cartLine } from "../src/pages/cart.mjs";
import { checkoutLine } from "../src/pages/checkout.mjs";
import { invoiceLine } from "../src/pages/invoice.mjs";
import { receiptLine } from "../src/pages/receipt.mjs";
import { refundLine } from "../src/pages/refund.mjs";
import { wishlistLine } from "../src/pages/wishlist.mjs";
import { searchLine } from "../src/pages/search.mjs";
import { productLine } from "../src/pages/product.mjs";
import { bundleLine } from "../src/pages/bundle.mjs";
import { couponLine } from "../src/pages/coupon.mjs";
import { shippingLine } from "../src/pages/shipping.mjs";
import { subscriptionLine } from "../src/pages/subscription.mjs";
import { giftCardLine } from "../src/pages/gift-card.mjs";
import { orderListLine } from "../src/pages/order-list.mjs";
import { orderDetailLine } from "../src/pages/order-detail.mjs";
import { reminderLine } from "../src/pages/reminder.mjs";
import { exportLine } from "../src/pages/export.mjs";
import { dashboardLine } from "../src/pages/dashboard.mjs";

const cases = [
  [cartLine, "cart: 12.99 €"],
  [checkoutLine, "checkout: 12.99 €"],
  [invoiceLine, "invoice: 26 $"],
  [receiptLine, "receipt: 13 €"],
  [refundLine, "refund: 12.99 €"],
  [wishlistLine, "wishlist: 12.99 $"],
  [searchLine, "search: 12.99 €"],
  [productLine, "product: 25.98 €"],
  [bundleLine, "bundle: 13 $"],
  [couponLine, "coupon: 13 €"],
  [shippingLine, "shipping: 12.99 €"],
  [subscriptionLine, "subscription: 12.99 $"],
  [giftCardLine, "gift card: 25.98 €"],
  [orderListLine, "order list: 12.99 €"],
  [orderDetailLine, "order detail: 13 $"],
  [reminderLine, "reminder: 13 €"],
  [exportLine, "export: 12.99 €"],
  [dashboardLine, "dashboard: 25.98 $"],
];

for (const [line, expected] of cases) {
  test(line.name, () => assert.equal(line(1299), expected));
}
