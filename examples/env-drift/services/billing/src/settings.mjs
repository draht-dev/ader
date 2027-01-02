const { STRIPE_KEY } = process.env;

export const settings = {
  stripe_key: STRIPE_KEY,
  invoice_bucket: process.env.INVOICE_BUCKET,
  log_level: process.env["LOG_LEVEL"],
};
